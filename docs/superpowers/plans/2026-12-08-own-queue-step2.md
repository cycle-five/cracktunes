# Own queue, step 2: the owner changes — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** crack-music keeps each guild's queue in its own list and tells a player to play one track at a time; songbird's built-in `TrackQueue` is no longer used.

**Architecture:** A `GuildQueue` per guild (plain entries, flags, a sync state lock) decides what plays. It sends ordered commands to a `Player` on its own task and hears the player's events on the same task; a second task delivers ended tracks and per-track signals to listeners. `SongbirdPlayer` is the one module that names songbird's track types; a scripted `FakePlayer` stands in for it in every queue test.

**Tech Stack:** Rust, tokio (`mpsc::unbounded_channel`, `oneshot`), `std::sync::Mutex` for queue state, `async_trait`, the CycleFive songbird fork (unchanged pin), clippy `disallowed-types` / `disallowed-methods`.

**Spec:** `docs/superpowers/specs/2026-12-08-own-queue-design.md` (step 2 of "Order of work"). Step 1's plan: `docs/superpowers/plans/2026-12-08-own-queue-step1.md`.

## Global Constraints

- No behaviour change a user can see: replies, audit rows, queue order, resume after restart, the gap between songs. Existing tests keep their assertions; only their setup changes. Differences this plan accepts are listed under "Rulings" and nowhere else.
- No songbird track or queue type (`songbird::tracks::{Track, TrackHandle, TrackQueue, TrackState, PlayMode, LoopState}`, `songbird::events::TrackEvent`) outside `crack-music/src/music/songbird_player.rs`, test code included. The lint is met by design, not by `#[expect]`.
- A `QueueEntry`, `QueueView`, `PlayRequest` or `PlayerEvent` never has a songbird track type in a field.
- Lock order: queue state lock, then `Call` lock. The queue state lock is a `std::sync::Mutex` and is never held across an `.await`. Nothing slow (Discord HTTP, resolution, the database, yt-dlp) runs under it or on the queue's driver task.
- An event for an entry that is neither current nor departing is ignored.
- Every entry that was current gets exactly one `TrackEnded`.
- Typed serde only; explicit imports (no globs outside tests); `#[expect(..., reason = "...")]`, never `#[allow]`; never `cargo update -p songbird`; `--locked` on every cargo command.
- No test touches the live network. Tests of queue behaviour use `FakePlayer`.
- Run every cargo test and clippy from a script file under the memory cap, with the branch's own target dir:
  `systemd-run --user --scope --quiet -p MemoryMax=12G -p MemorySwapMax=0 -p OOMPolicy=continue -- bash <script>`, where the script exports `AWS_LC_SYS_USE_SYSTEM=0` and `CARGO_TARGET_DIR=/home/lothrop/.cache/cargo-target-ownq`. Never `cargo clean` `~/.cache/cargo-target`.
- Postgres for DB tests: the local container `pg` (`docker --context default`); do not start another.
- Commits: no `git add -A`; every commit message ends with exactly `Co-Authored-By: Claude & Lothrop (cycle.five@proton.me)` and no other `Co-Authored-By` line.
- Each task ends with `cargo check --workspace --all-targets --locked` clean, unless the task says otherwise.

## Rulings (made while planning; each with its cost if wrong)

1. **An entry carries a plain link plus an optional warm input.** `/play` resolves a link by running yt-dlp once and hands songbird the input that already holds the stream. Rebuilding from the link at play time would run yt-dlp a second time and delay first audio by 1–3 s. So `PlaySource` = `PlayLink` (plain) + an opaque `Warm` the songbird player may use once. Cost if wrong: a non-songbird player ignores `Warm` and resolves from the link, which is what the spec wanted everywhere.
2. **Sync primitives keep their `&Call` parameter, async ones their `&Arc<Mutex<Call>>`,** used only to read the voice channel for the audit row. The queue itself comes from the `QueueGuard`. Cost: the spec said "no `&Call`"; project 2 revisits this when Lavalink may hold the voice connection.
3. **Player commands run on the queue's driver task, never in the caller.** Callers of sync primitives hold the `Call` lock today; a player that locked the `Call` in the caller would deadlock. Cost: a few milliseconds of channel hop per command.
4. **Listeners run on a second per-guild task, not the driver task.** `/gp`'s listener seeks from inside its callback; on the driver task that would wait on itself. Cost: an ended track is announced a moment after the next one was started, never before.
5. **A skipped or stopped current entry "departs":** it leaves the list at once, the next entry starts, and its one `TrackEnded` is published when the player reports the stop, so play time and position are real (metrics and `/gp` read them). The spec said "published at the moment of removal". Cost: a player that never reports leaves a departing entry unannounced until the queue is discarded.
6. **Leaving voice publishes nothing.** songbird fires no `End` when a `Call` is dropped today; announcing ends at leave would run autoplay on a queue being discarded. Cost: a `/gp` game or a metric misses one end at leave, as today.
7. **An upcoming entry that is removed, cleared or stopped before it played publishes no `TrackEnded`** (spec: only entries that were current). Today songbird fires `End` for each. Cost: the tracks-ended metric no longer counts never-played tracks.
8. **`Playback` is `None` when the player does not answer for position,** as today, although paused and repeat now come from the queue's flags. Cost: a stalled driver still hides the flags from the status card.
9. **Resume keeps today's sequence** (enqueue, seek, then pause), so `PlayRequest` has no start-position or start-paused option. Cost: none seen.
10. **Preload is proven by construction and on TuneTitan, not offline.** songbird's tick-controlled test driver is `#[cfg(test)]` inside songbird, so no test of ours can make a standalone `Call` play. `SongbirdPlayer` uses exactly the calls `TrackQueue::add_with_preload` and `SongPreloader` use (`Call::play(track.pause())`, an `Event::Delayed(duration − 5 s)` handler on the playing track, `TrackHandle::make_playable`, `TrackHandle::play`). The check on TuneTitan: songbird's own log shows `Firing Preparing` for the next track about five seconds before `Firing End` of the current one. Cost if wrong: a gap between songs, found on TuneTitan before production.

## Review Focus

1. **A track ends while a reorder is in flight** (shuffle, move, play-next in the last five seconds): the prepared track must be the entry that is actually next, and a stale prepared track must be discarded, never played. Test in Task 2 (`the_prepared_entry_follows_every_reorder`) and Task 3 (`a_stale_prepared_track_is_discarded`).
2. **A late or duplicate player event** for a track already skipped: it must not advance the queue a second time. Test in Task 2 (`a_stale_event_is_ignored`, `a_duplicate_end_advances_once`).
3. **Skip while paused, and remove of the playing track while paused:** the next track plays and the paused flag clears. Test in Task 2 (`a_skip_while_paused_plays_the_next`).
4. **A caller holding the `Call` lock calls a queue primitive** (the `/gp` commands, `/stop`, autopause do today): it must return without waiting on the player. Test in Task 4 (`a_primitive_under_the_call_lock_does_not_wait`), against `SongbirdPlayer` on a standalone call.
5. **A track that cannot start** (no call registered, a link yt-dlp would refuse): it must end as failed, name itself through `track_failed`, and the queue must move on. Test in Task 2 (`a_failed_track_advances`) and Task 3 (`play_without_a_call_reports_a_failure`).

---

## File structure

| File | Role |
| --- | --- |
| `crack-music/src/music/player.rs` (new) | `Player` trait, `PlayRequest`, `PlayerEvent`, `Progress`, `PlayLink`, `PlaySource`, `Warm`; `FakePlayer` behind `#[cfg(any(test, feature = "test-support"))]`. Names no songbird track type. |
| `crack-music/src/music/guild_queue.rs` (new) | `GuildQueue`, `Queues`, the driver and listener tasks, watchers, readers. Names no songbird track type. |
| `crack-music/src/music/songbird_player.rs` (new) | `SongbirdPlayer`, walk-on themes, `Guarded`, `add_guarded_global`, `any_track_playing`. The one `#![expect(clippy::disallowed_types)]`. |
| `crack-music/src/music/queue.rs` | The audited primitives, same names and audit rows, over `GuildQueue`. |
| `crack-music/src/music/playing.rs` | Shrinks to `QueueListener`, `TrackListener`, `PlayingTrack` (an id-based handle). No songbird types. |
| `crack-music/src/music/track_data.rs` | Deleted (`MUSIC_SEARCH_SUFFIX` moves to `music/query.rs`). |
| `crack-music/src/music/view.rs` | Unchanged types. |

---

### Task 1: The player interface and the fake player

**Files:**
- Create: `crack-music/src/music/player.rs`
- Modify: `crack-music/src/music/mod.rs` (`pub mod player;`)

**Interfaces:**
- Consumes: `music::view::{Ending, EndKind, TrackGone}`; `serenity::all::ChannelId`.
- Produces (all `pub`):

```rust
/// What to play, as plain data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayLink {
    /// An http(s) link for yt-dlp (`crack_types::ytdl_for_url`).
    Url(String),
    /// An http(s) file fetched as it is (a Discord attachment).
    Direct(String),
    /// Search text for yt-dlp's `ytsearch1:`.
    Search(String),
}

/// An already-resolved input a player may use once instead of the link.
/// Opaque: only the player that understands it downcasts it.
pub struct Warm(Box<dyn std::any::Any + Send>);
impl Warm {
    pub fn new<T: std::any::Any + Send>(inner: T) -> Self;
    /// The inner value if it is a `T`; otherwise `self` back.
    pub fn take<T: std::any::Any + Send>(self) -> Result<T, Self>;
}

pub struct PlaySource { pub link: PlayLink, pub warm: Option<Warm> }
impl PlaySource {
    pub fn url(url: impl Into<String>) -> Self;      // warm: None
    pub fn direct(url: impl Into<String>) -> Self;
    pub fn search(text: impl Into<String>) -> Self;
    pub fn warmed(link: PlayLink, warm: Warm) -> Self;
}

pub struct PlayRequest {
    pub id: uuid::Uuid,
    pub link: PlayLink,
    pub warm: Option<Warm>,
    /// The guild's volume, if the queue has been told one.
    pub volume: Option<f32>,
    /// When, on this track's own timeline, to ready whatever is prepared.
    pub preload_at: Option<std::time::Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress { pub position: Duration, pub play_time: Duration, pub volume: f32 }

#[derive(Debug, Clone, PartialEq)]
pub enum PlayerEvent {
    Playable(uuid::Uuid),
    /// The track errored; an `Ended` with `EndKind::Failed` follows.
    Errored(uuid::Uuid, Ending),
    Ended(uuid::Uuid, Ending),
}

#[async_trait]
pub trait Player: Send + Sync + 'static {
    /// Start `req` now. A prepared track with the same id is used as it is.
    /// A track that cannot start is reported as `Ended` with `EndKind::Failed`.
    async fn play(&self, req: PlayRequest);
    /// Hold `req` as the likely next track, replacing any other prepared one.
    async fn prepare(&self, req: PlayRequest);
    async fn forget_prepared(&self);
    /// Stop track `id`. A track that was played reports exactly one `Ended`.
    async fn stop(&self, id: uuid::Uuid);
    async fn pause(&self);
    async fn resume(&self);
    async fn set_volume(&self, volume: f32);
    async fn set_looping(&self, on: bool);
    /// Not bounded here; the queue applies the limit it wants.
    async fn seek(&self, id: uuid::Uuid, to: Duration) -> Result<(), TrackGone>;
    /// `None`: `id` is not playing, or no answer within `TRACK_INFO_TIMEOUT`.
    async fn progress(&self, id: uuid::Uuid) -> Option<Progress>;
    async fn voice_channel(&self) -> Option<ChannelId>;
}

/// Makes a guild's player, given where to send its events.
pub type PlayerFactory = Arc<
    dyn Fn(GuildId, tokio::sync::mpsc::UnboundedSender<PlayerEvent>) -> Arc<dyn Player> + Send + Sync,
>;
```

- `FakePlayer` (`#[cfg(any(test, feature = "test-support"))]`, `pub`):

```rust
#[derive(Debug, Clone, PartialEq)]
pub enum FakeCall {
    Play { id: Uuid, link: PlayLink, warm: bool, volume: Option<f32>, preload_at: Option<Duration> },
    Prepare { id: Uuid },
    ForgetPrepared,
    Stop(Uuid), Pause, Resume, Volume(f32), Looping(bool), Seek(Uuid, Duration),
}
impl FakePlayer {
    pub fn new(events: UnboundedSender<PlayerEvent>) -> Arc<Self>;
    /// Every command received, in order.
    pub fn calls(&self) -> Vec<FakeCall>;
    pub fn clear_calls(&self);
    /// `stop(id)` sends `Ended(id, Stopped)` by itself (default true).
    pub fn auto_end_on_stop(&self, on: bool);
    pub fn playable(&self, id: Uuid);
    pub fn finish(&self, id: Uuid, play_time: Duration);          // Ended, EndKind::Finished
    pub fn fail(&self, id: Uuid, error: &str);                    // Errored then Ended, EndKind::Failed, FailReason::Open
    pub fn emit(&self, event: PlayerEvent);                       // raw: late or duplicate events
    pub fn set_progress(&self, progress: Option<Progress>);       // answer for any id
    pub fn set_channel(&self, channel: Option<ChannelId>);
    pub fn set_seek_result(&self, result: Result<(), TrackGone>); // default Ok
    /// A factory that makes one `FakePlayer` per guild and remembers each.
    pub fn factory() -> (PlayerFactory, FakePlayers);
}
/// `FakePlayers::of(guild) -> Option<Arc<FakePlayer>>`.
```

- [ ] **Step 1: Write the failing tests** in `player.rs` (`mod tests`):
  - `warm_gives_back_its_value_once`: `Warm::new(7u32).take::<u32>() == Ok(7)`; `Warm::new(7u32).take::<String>()` is `Err`.
  - `the_fake_records_commands_in_order`: play, prepare, pause, stop → `calls()` equals the four `FakeCall`s; `warm: false` for a source without one.
  - `the_fake_ends_a_stopped_track_by_itself`: after `stop(id)` the receiver holds `PlayerEvent::Ended(id, Ending { kind: EndKind::Stopped, play_time: ZERO, position: ZERO })`; with `auto_end_on_stop(false)` it holds nothing.
  - `the_fake_scripts_a_failure`: `fail(id, "boom")` sends `Errored` then `Ended`, both `EndKind::Failed { reason: FailReason::Open, error: "boom" }`.
- [ ] **Step 2: Run** `cargo test -p crack-music --locked music::player` — expect compile failure (module missing).
- [ ] **Step 3: Implement** `player.rs` as above. The fake keeps its state in a `std::sync::Mutex`.
- [ ] **Step 4: Run** the same command — expect 4 passed. Then `cargo clippy -p crack-music --all-targets --locked -- -D warnings`.
- [ ] **Step 5: Commit** `crack-music: the Player interface and a scripted fake`.

---

### Task 2: `GuildQueue` — our own list, advancing, events

**Files:**
- Create: `crack-music/src/music/guild_queue.rs`
- Modify: `crack-music/src/music/mod.rs` (`pub mod guild_queue;`)

Nothing in the bot uses it yet; songbird's queue still runs the music after this task.

**Interfaces:**
- Consumes: Task 1; `music::view::*`; `music::playing::{QueueListener, TrackListener}` (the traits as they are); `ops::{SEEK_TIMEOUT, TRACK_INFO_TIMEOUT}`; `queue::preload_from_metadata`.
- Produces:

```rust
/// One entry to add: what readers see, and how to play it.
pub struct NewEntry { pub entry: QueueEntry, pub source: PlaySource }

pub struct GuildQueue { /* state: std::sync::Mutex<State>, player, channels */ }

impl GuildQueue {
    /// Spawns the driver and listener tasks; needs a tokio runtime.
    pub fn new(guild: GuildId, factory: &PlayerFactory) -> Arc<Self>;

    // ---- reads (pub) ----
    pub fn len(&self) -> usize;                       // current included
    pub fn is_empty(&self) -> bool;
    pub fn has_current(&self) -> bool;
    pub fn current(&self) -> Option<QueueEntry>;
    pub fn entries(&self) -> Vec<QueueEntry>;         // [0] is current
    pub fn paused(&self) -> bool;
    pub fn looping(&self) -> bool;
    pub async fn view(&self) -> QueueView;            // entries + player.voice_channel()
    pub async fn playback(&self) -> Option<Playback>;
    pub async fn playback_of(&self, id: Uuid) -> Option<Playback>;   // None unless id is current
    pub async fn view_and_playback(&self) -> (QueueView, Option<Playback>);
    pub async fn current_and_playback(&self) -> Option<(QueueEntry, Option<Playback>)>;
    pub async fn progress(&self) -> Option<Progress>; // of the current entry

    // ---- listeners (pub) ----
    pub fn add_listener(&self, listener: Arc<dyn QueueListener>);
    pub fn clear_listeners(&self);
    /// Everything sent so far has been acted on: commands by the player,
    /// events by the queue, announcements by the listeners.
    pub async fn settled(&self);

    // ---- changes (pub(crate): only music::queue calls these) ----
    pub(crate) fn push_back(&self, new: Vec<NewEntry>) -> Vec<QueueEntry>;
    pub(crate) fn insert_at(&self, index: usize, new: Vec<NewEntry>) -> Vec<QueueEntry>;
    pub(crate) fn remove_at(&self, index: usize) -> Option<QueueEntry>;
    pub(crate) fn remove_by_id(&self, id: Uuid) -> Option<(QueueEntry, usize)>;
    pub(crate) fn move_entry(&self, at: usize, to: usize) -> Option<QueueEntry>;
    pub(crate) fn drain(&self, range: std::ops::Range<usize>) -> usize;   // clamped; returns removed
    pub(crate) fn shuffle_upcoming(&self) -> usize;   // how many were reordered; < 2 changes nothing
    pub(crate) fn skip_current(&self) -> Option<QueueEntry>;
    pub(crate) fn stop_all(&self) -> usize;           // how many were queued
    pub(crate) fn set_paused(&self, paused: bool) -> bool;   // false: nothing is current
    pub(crate) fn set_looping(&self, on: bool) -> bool;      // false: nothing is current
    pub(crate) fn set_volume(&self, volume: f32);
    pub(crate) async fn seek(&self, id: Uuid, to: Duration, limit: Option<Duration>) -> SeekOutcome;
    pub(crate) fn watch(&self, id: Uuid, on: &[SignalKind], l: Arc<dyn TrackListener>) -> Result<(), TrackGone>;
    pub(crate) fn stop_entry(&self, id: Uuid) -> Result<(), TrackGone>;
}

/// Every guild's queue. Cheap to clone; clones share the map.
#[derive(Clone)]
pub struct Queues { /* Arc<DashMap<GuildId, Arc<GuildQueue>>>, PlayerFactory */ }
impl Queues {
    pub fn new(factory: PlayerFactory) -> Self;
    /// The guild's queue, made on first use.
    pub fn get(&self, guild: GuildId) -> Arc<GuildQueue>;
    /// How many entries the guild's queue holds, without making one.
    pub fn len_of(&self, guild: GuildId) -> usize;
    /// Drop the guild's queue. Publishes nothing (ruling 6).
    pub fn discard(&self, guild: GuildId);
}
```

**Behaviour the tests pin down** (all through `FakePlayer`; each test awaits `settled()` before asserting):

- State: `entries: VecDeque<Item>` with `[0]` current, `departing: HashMap<Uuid, QueueEntry>`, `paused`, `looping`, `volume: Option<f32>`, `prepared: Option<Uuid>`. `Item` = `QueueEntry` + `PlayLink` + `Option<Warm>`.
- Every change ends with one reconcile under the state lock, which pushes commands onto the command channel in this order: `Stop(old current)` if the current entry left by a skip, stop or removal; `Play(new current)` if the current entry is new; `ForgetPrepared` if `prepared` is set and is not `entries[1]`; `Prepare(entries[1])` if there is one and it is not prepared. `Play` and `Prepare` carry `volume` and `preload_at = preload_from_metadata(entry.meta)`. A `Warm` is moved into the first request that uses the entry.
- The current entry changing clears `paused` and `looping`.
- Index 0 is the current entry. `remove_at(0)` and `remove_by_id(current)` make it depart like a skip. `move_entry` with `at == 0` or `to == 0`, and `insert_at(0, ..)` while something is current, are clamped to 1.
- Driver task: runs commands in order against the player; on `PlayerEvent::Ended(id, ending)`: if `id` is current, pop it, reconcile, announce `TrackEnded`; if `id` is departing, remove it from `departing` and announce; otherwise ignore. `Playable` and `Errored` go to that id's watchers if it is current or departing, otherwise ignored.
- Listener task: for each announcement, in order, call every `QueueListener::tracks_ended(&[ended])`, then the entry's `Ended` watchers; for signals, the matching watchers. Each call is wrapped in `catch_unwind` (as `playing::Guarded` does) and a panic is logged with `tracing::error!`, so one panicking listener stops nothing. A watcher that answers `Watch::Cancel` is removed for that signal kind. An entry's watchers are dropped after its `Ended` is delivered.
- `watch` on an id that is not current, upcoming or departing is `Err(TrackGone)`.
- `stop_entry(id)`: current → departs (as skip, no audit); upcoming → removed, nothing announced; otherwise `Err(TrackGone)`.
- `seek`: await `settled()`-style barrier on the command channel only (so a `Play` just queued has reached the player), then `player.seek`, bounded by `limit` when given. Not current → `SeekOutcome::Failed`.
- `playback*`: `None` when nothing is current or `player.progress(id)` is `None`; otherwise `Playback { position, play_time, playing: !paused, paused, looping }`.
- Both tasks hold a `Weak<GuildQueue>` and end when the queue is dropped.

- [ ] **Step 1: Write the failing tests** (`mod tests` in `guild_queue.rs`; helper `fn queue() -> (Arc<GuildQueue>, Arc<FakePlayer>)` and `fn entry(title) -> NewEntry` with `PlaySource::url("https://example.invalid/<title>")` and a 200 s duration):
  - `the_first_entry_plays_and_the_second_is_prepared`: push a, b → calls `[Play{a, preload_at: Some(195s)}, Prepare{b}]`.
  - `an_end_starts_the_next_without_a_new_prepare_of_it`: push a, b, c; `finish(a)` → calls after clear are `[Play{b}, Prepare{c}]`; `entries()` ids are `[b, c]`.
  - `a_failed_track_advances`: `fail(a, "boom")` → b is current; the listener heard a with `EndKind::Failed { error: "boom", .. }`.
  - `a_stale_event_is_ignored`: `emit(Ended(random id))` and `emit(Ended(b))` while a is current → `entries()` unchanged, listener heard nothing.
  - `a_duplicate_end_advances_once`: `finish(a)` twice → current is b, listener heard a once.
  - `a_skip_departs_and_is_announced_once_with_the_players_times`: `auto_end_on_stop(false)`; `skip_current()` → calls `[Stop(a), Play{b}]`, listener heard nothing yet; `emit(Ended(a, Ending{kind: Stopped, play_time: 30s, position: 30s}))` → listener heard a with 30 s; a second identical emit is ignored.
  - `a_skip_while_paused_plays_the_next`: `set_paused(true)`, `skip_current()` → `paused()` is false, calls include `Play{b}` and no `Resume`.
  - `a_skip_during_prepare_uses_the_prepared_entry`: push a, b; skip a → `Play{b}` is sent and no `ForgetPrepared` before it.
  - `the_prepared_entry_follows_every_reorder`: push a, b, c, d; after each of `move_entry(3, 1)`, `remove_at(1)`, `insert_at(1, [e])`, `shuffle_upcoming()` the last `Prepare` in `calls()` names `entries()[1]`, and a `ForgetPrepared` precedes it whenever the prepared id changed.
  - `repeat_is_cleared_when_the_track_changes`: `set_looping(true)` → `Looping(true)` sent; `finish(a)` → `looping()` is false and no `Looping` call follows.
  - `stop_empties_the_queue_and_announces_only_the_current`: push a, b, c; `stop_all()` returns 3 → calls end `[.., Stop(a), ForgetPrepared]`; listener heard exactly a; `paused()` and `looping()` false.
  - `removing_an_upcoming_entry_announces_nothing`.
  - `the_volume_rides_on_the_next_play`: `set_volume(0.3)` → `Volume(0.3)`; `finish(a)` → `Play{b, volume: Some(0.3)}`.
  - `a_watcher_hears_playable_and_the_end_then_is_dropped`, `a_cancelled_watcher_hears_no_more`, `watching_an_unknown_id_is_refused`.
  - `a_panicking_listener_does_not_stop_the_queue`: a listener that panics on the first end; `finish(a)`, `finish(b)` → a second listener heard both.
  - `seek_waits_for_the_play_to_reach_the_player`: push a, then at once `seek(a, 5s, None)` → `calls()` is `[Play{a}, Seek(a, 5s)]`, outcome `Done`; `seek(b, ..)` on a non-current id → `Failed`; with `set_seek_result(Err(..))` → `Failed`.
  - `playback_reads_flags_from_the_queue_and_position_from_the_player`; `playback_is_none_when_the_player_does_not_answer`.
  - `changes_do_not_wait_on_the_player`: a `Player` whose `play` never returns; `push_back`, `skip_current`, `stop_all` all return (wrap in `tokio::time::timeout(100ms, ..)` via `spawn_blocking`-free direct calls; they are sync).
  - `discard_drops_the_queue_and_announces_nothing`; `queues_get_returns_the_same_queue`.
- [ ] **Step 2: Run** `cargo test -p crack-music --locked music::guild_queue` — expect compile failure.
- [ ] **Step 3: Implement** `guild_queue.rs`. Commands are an internal `enum Cmd { Play(PlayRequest), Prepare(PlayRequest), ForgetPrepared, Stop(Uuid), Pause, Resume, Volume(f32), Looping(bool), Barrier(oneshot::Sender<()>) }` on an unbounded channel; announcements are an internal enum on a second unbounded channel with its own barrier. `settled()` sends a driver barrier, awaits it, then a listener barrier, awaits it, twice (an event handled by the driver can produce a command and an announcement).
- [ ] **Step 4: Run** the tests — expect all passed. Run them five times in a row (`for i in 1 2 3 4 5`) to catch ordering flakes. Clippy as in Task 1.
- [ ] **Step 5: Commit** `crack-music: GuildQueue, our own list with a player underneath`.

---

### Task 3: `SongbirdPlayer`

**Files:**
- Create: `crack-music/src/music/songbird_player.rs`
- Modify: `crack-music/src/music/mod.rs`; `clippy.toml` (the comment naming the allowed modules gains `music::songbird_player`)

Still additive: the bot does not use it yet.

**Interfaces:**
- Consumes: Task 1; `sources::retry::retry_refused`; `sources::proxy_fallback::with_proxy_fallback`; `crack_types::ytdl_for_url`; `playing::{ending_of, Guarded}` (as they are today; Task 4 moves them here).
- Produces:

```rust
pub struct SongbirdPlayer { /* where the Call comes from, slots, events tx, http client */ }
impl SongbirdPlayer {
    /// Drives whatever `Call` songbird has registered for `guild` at each command.
    pub fn for_guild(songbird: Arc<Songbird>, guild: GuildId, http: reqwest::Client,
                     events: UnboundedSender<PlayerEvent>) -> Arc<Self>;
    /// Drives this one call: tests.
    pub fn on_call(call: Arc<Mutex<Call>>, http: reqwest::Client,
                   events: UnboundedSender<PlayerEvent>) -> Arc<Self>;
    /// The factory `Queues::new` takes in production.
    pub fn factory(songbird: Arc<Songbird>, http: reqwest::Client) -> PlayerFactory;
}
impl Player for SongbirdPlayer { .. }

/// The songbird input for a link: `Url` through `ytdl_for_url` then
/// `with_proxy_fallback`; `Direct` through `HttpRequest`; `Search` through
/// `YoutubeDl::new_search`. Every one is wrapped in `retry_refused`.
pub(crate) fn input_for(link: &PlayLink, http: &reqwest::Client) -> Result<Input, CrackedError>;
/// A warm input for `PlaySource::warmed`.
pub fn warm_input(input: Input) -> Warm;
```

**Behaviour:**
- Slots (`std::sync::Mutex`, shared with the preload-mark handler): `current: Option<(Uuid, TrackHandle)>`, `prepared: Option<(Uuid, TrackHandle)>`, `mark_passed: bool`.
- Building a track for a request: input = the request's `Warm` downcast to `Input` if present, else `input_for(link)`; then `retry_refused`; `Track::new_with_uuid(input, id)`, `.volume(v)` when given, `.pause()`. Before it is handed to the driver, attach on `track.events` at `Duration::ZERO`: `End`, `Error` and `Playable` handlers that send `PlayerEvent::{Ended, Errored, Playable}` (each wrapped in `Guarded`), and, when `preload_at` is `Some(t)`, an `Event::Delayed(t)` handler that, if this track is still `current`, sets `mark_passed` and calls `make_playable()` on the prepared handle (sync form, result dropped), exactly as songbird's `SongPreloader`.
- `play(req)`: if `prepared` has `req.id`, move it to `current`, `set_volume` if given, `handle.play()`. Otherwise build, `call.play(track)` under a brief `Call` lock, store as `current`, `handle.play()`. Either way `mark_passed = false`. No call registered, or `input_for` refused the link: send `Ended(id, Ending { kind: EndKind::Failed { reason: FailReason::Open, error }, play_time: ZERO, position: ZERO })` and log at `warn`.
- `prepare(req)`: stop and drop a prepared track with another id; build and `call.play(track)` (it stays paused); store; if `mark_passed`, `make_playable()` at once.
- `forget_prepared()`: stop and drop it. `stop(id)`: stop the handle in `current` or `prepared` with that id; an already-ended handle is not an error.
- The `End` handler clears `current` if it holds that id.
- `pause` / `resume` / `set_volume` / `set_looping` act on `current`; a missing or ended track is logged at `debug`, not an error.
- `seek(id, to)`: the handle with that id, `seek(to).result_async()`. `progress(id)`: `get_info()` under `TRACK_INFO_TIMEOUT`. `voice_channel()`: `call.lock().await.current_channel()`.
- The `Call` lock is held only around `call.play(..)` and `current_channel()`.

- [ ] **Step 1: Write the failing tests** (standalone call from `ops::test_support::offline_call()`; a standalone call plays nothing, so tests assert on slots, on what is sent, and on handlers called directly):
  - `a_url_link_builds_a_lazy_input`; `a_link_ytdlp_would_refuse_is_an_error` (`input_for(&PlayLink::Url("--evil".into()), ..)` is `Err`); `a_direct_link_does_not_go_through_ytdlp` (the input is `Input::Lazy`; assert by building with a `Url` that would be refused as `Direct` and getting `Ok`).
  - `every_input_gets_the_refused_stream_retry`: build through the player with a `Warm` made from `sources::retry::refuses_once()`; `create_async()` on the built track's input succeeds and the counter reads 2 (mirrors `queue.rs`'s `a_queued_track_retries_a_refused_stream`).
  - `play_then_prepare_fills_both_slots`; `playing_the_prepared_id_reuses_its_track` (the handle's uuid in `current` after `play(b)` is the one `prepare(b)` created; no third track was built: count via a test-only counter of tracks handed to the call).
  - `a_stale_prepared_track_is_discarded`: `prepare(b)` then `prepare(c)` → `prepared` holds c; b's handle reports stopped or gone.
  - `play_without_a_call_reports_a_failure`: `for_guild` on a `Songbird` with no call → the receiver holds `Ended(id, Failed { reason: Open, .. })`.
  - `the_preload_mark_readies_the_prepared_track`: call the mark handler's `act` directly with `current = a`, `prepared = b` → `mark_passed` is true; with `current` holding another id → `mark_passed` stays false.
  - `preparing_after_the_mark_readies_at_once`: set `mark_passed`, `prepare(b)` → no panic, slot filled (the `make_playable` call is observable only as not erroring offline).
  - `the_end_handler_reports_and_clears_the_slot`: call the `End` adapter's `act` with a constructed `TrackState` (`PlayMode::Stop`) for the current handle → receiver holds `Ended(id, Stopped)`, `current` is `None`.
- [ ] **Step 2: Run** `cargo test -p crack-music --locked music::songbird_player` — expect compile failure.
- [ ] **Step 3: Implement.** `#![expect(clippy::disallowed_types, reason = "the songbird player: the one module that drives songbird tracks")]` at the top; each banned songbird method (`Call::play`, `Songbird::get`, `Track::new_with_uuid`, `TrackHandle::stop`, `add_event`) gets its own `#[expect(clippy::disallowed_methods, reason = "...")]` on the smallest function that needs it.
- [ ] **Step 4: Run** the tests, then clippy for crack-music.
- [ ] **Step 5: Commit** `crack-music: SongbirdPlayer, one track and a prepared next`.

---

### Task 4: crack-music switches to the own queue

**Files:**
- Modify: `crack-music/src/music/{mod.rs, lease.rs, queue.rs, playing.rs, remote.rs, disconnect.rs, query.rs, autoplay.rs, songbird_player.rs}`, `crack-music/src/music/ops/{mod.rs, add.rs, edit.rs, skip.rs, end.rs, playback.rs, test_support.rs}`, `crack-music/src/sources/youtube.rs`, any other crack-music file the compiler names
- Delete: `crack-music/src/music/track_data.rs`

**After this task `cargo check -p crack-music --all-targets --locked` and `cargo test -p crack-music --locked` pass. crack-core, crack-web and crack-gp do not compile until Task 5; that is expected and this task does not touch them.**

**Interfaces produced (what Task 5 codes against):**
- `MusicData` gains `pub queues: Queues`. `test_support::test_music_data()` builds it with `FakePlayer::factory()`; add `pub fn fake_player(data: &MusicData) -> Arc<FakePlayer>` (the guild `GUILD`'s, created on demand) so a test can script ends.
- `QueueGuard::queue(&self) -> &Arc<GuildQueue>`: `lock_queue` fetches it from `queues` when the lease is taken.
- Readers are `GuildQueue` methods (Task 2). The free functions `playing::{queue_view, current_entry, queue_len, queued, has_current, playback, playback_of_entry, view_and_playback, current_and_playback, seek_current, set_current_volume, watch_queue}` are deleted. Replacements: `queue.view().await`, `queue.current()`, `queue.len()`, `queue.has_current()`, `queue.playback().await`, `queue.playback_of(id).await`, `queue.view_and_playback().await`, `queue.current_and_playback().await`; and in `music::queue`:
  - `pub async fn seek_current(queue: &GuildQueue, id: Uuid, to: Duration) -> SeekOutcome` (bounded by `SEEK_TIMEOUT`)
  - `pub fn set_current_volume(queue: &GuildQueue, volume: f32)` (stored, and applied to the current track)
  - `queue.add_listener(Arc::new(listener))` / `queue.clear_listeners()` replace `watch_queue`.
- The audited primitives in `music::queue` keep their names, parameters and return types, with these changes only:
  - `pause_queue` / `resume_queue` return `Result<(), TrackGone>` (always `Ok` today; the type stays a `Result` so callers and tests keep their shape).
  - `new_track(source: PlaySource, metadata: Option<AuxMetadata>, requester: Option<UserId>) -> QueuedTrack`; `QueuedTrack` now wraps a `NewEntry` (id minted here with `Uuid::new_v4()`; a missing requester is `Requester::Auto`).
  - `build_track` validates the link exactly as before (call `ytdl_for_url` and drop the result, so the same `CrackedError` comes back) and returns a `QueuedTrack` with `PlaySource::url(..)`.
  - `enqueue_input_back(guard, call, source: PlaySource, metadata, preload)`: `preload` stays in the signature and is ignored (the queue derives it from metadata); say so in the doc comment.
  - `TrackReadyData.source: PlaySource`.
  - `enqueue(call: &mut Call, ..)`, `record_add`, `track_ref` and `songbird_queue` are deleted or made private to the module as the implementer finds callers; `music::audit::track_ref_of(&QueueEntry)` is the one way to a `TrackRef`.
  - `play_theme_beside_queue(call: &mut Call, track: QueuedTrack, uuid, volume) -> PlayingTrack` moves to `songbird_player.rs` and is re-exported from `music::queue` under the same path. It builds the input with `input_for` / the warm input, as a queue track does.
- `PlayingTrack` stays in `music::playing` with the same public methods (`id`, `watch`, `seek`, `stop`): it holds `Arc<dyn TrackControl>`, a `pub(crate)` trait with those four methods. A queue entry's implementation calls `GuildQueue::{watch, seek(.., None), stop_entry}`; a theme's lives in `songbird_player.rs` over its handle, with step 1's adapters.
- `Guarded`, `add_guarded_global`, `any_track_playing`, `ending_of` move to `songbird_player.rs`; `music::playing` re-exports the first three so crack-core's paths keep working.
- `NewQueryType::get_track_source_and_metadata` and the `sources::youtube` functions it calls return `(PlaySource, Vec<NewAuxMetadata>)`: the link is the resolved `source_url` (or the search text when there is none), the already-resolved input rides along as `warm_input(input)`. A Discord attachment is `PlaySource::direct(url)`.
- `music::disconnect::disconnect` counts `data.queues.len_of(guild)` before `manager.remove` and calls `data.queues.discard(guild)` after a successful leave. Same `Action::Leave { discarded }` row.
- `ops::*`: same public functions and outcomes. `pause_on` / `resume_on` / `repeat_on` / `seek_on` / `volume_on` and the edit, skip, add and end ops read and change the queue through `g.queue()` (or `cx.data.queues.get(cx.guild_id)` where no lease is held). `repeat_on(.., None)` toggles from `queue.looping()`. `volume_now` reads `queue.progress().await.map(|p| p.volume)` with the same `FALLBACK_TRACK_VOLUME`. `OpRefused::SeekFailed` keeps its payload type if it is not a banned type; otherwise it carries the error text.
- `remote::{queue_state, ..}` read through `data.queues.get(guild)`.

**Primitive semantics to keep, literally** (the existing tests in `queue.rs` and `ops/*` are the check):
- `enqueue_resolved_track_next` and `queue_track_ready_front`: with three or more entries after the add, the new one goes to index 1; otherwise it stays where it went in. `queue_track_ready_front` returns the view from before the move.
- `enqueue_resolved_tracks_at(offset)`: the i-th track lands at `(i + offset).min(len)`.
- `force_skip_top_track`: records `Action::Skip { track: Some(..) }` only if something was current; returns the view after the skip.
- `stop_queue` records `Action::Stop { removed }` with the count before the stop, only if `removed > 0`.
- `pause_queue` / `resume_queue` record nothing when nothing is current.
- `shuffle_behind_current` records only when two or more upcoming entries were reordered. Keep `fisher_yates`.

- [ ] **Step 1: Change `test_support.rs` first**, so the existing tests drive the new code: `test_music_data()` with fake queues; `queue_on` enqueues `PlaySource::url(format!("https://example.invalid/{i}"))`; `ids_of(data)` reads `data.queues.get(GUILD).entries()`. Keep `offline_call()` (primitives still take a call for the audit channel).
- [ ] **Step 2: Add the new tests:**
  - `queue.rs`: `a_primitive_under_the_call_lock_does_not_wait` — a `MusicData` whose `queues` uses `SongbirdPlayer::on_call(call.clone(), ..)` as the factory; hold `call.lock().await` and call `stop_queue`, `pause_queue`, `move_track` inside `tokio::time::timeout(Duration::from_secs(1), async { .. })`; they return; after the lock is released `queue.settled()` completes.
  - `queue.rs`: `a_built_track_carries_its_link_and_no_warm_input`; `a_refused_link_is_refused_at_build_time` (same error variant as on master).
  - `query.rs` or `sources/youtube.rs`: `a_resolved_link_keeps_its_warm_input` — on a source whose resolution is stubbed in existing tests, the returned `PlaySource` has `warm.is_some()` and `link == PlayLink::Url(source_url)`. If no existing test stubs resolution without the network, assert on the pure function that builds the `PlaySource` from `(Input, &[NewAuxMetadata])` and say so in the report.
  - `disconnect.rs`: existing leave tests, with the queue filled through the fake; add `leaving_discards_the_queue` (`len_of` is 0 after).
- [ ] **Step 3: Rewrite** `queue.rs`, `playing.rs`, `lease.rs`, the ops, `remote.rs`, `disconnect.rs`, `query.rs` / `sources` as above; delete `track_data.rs`. Tests that asserted on a `TrackHandle` assert on the entry; tests of `playing.rs`'s songbird adapters move with the adapters into `songbird_player.rs` or are deleted when what they tested no longer exists (list each deleted test and why in the report).
- [ ] **Step 4: Run** `cargo test -p crack-music --locked` — all pass. `cargo clippy -p crack-music --all-targets --locked -- -D warnings`. `grep -rn "songbird::tracks\|TrackHandle\|TrackQueue\|TrackEvent" crack-music/src --include=*.rs | grep -v songbird_player.rs` prints nothing but comments.
- [ ] **Step 5: Commit** `crack-music: the queue is our own list; songbird plays one track`.

---

### Task 5: crack-core, crack-web and crack-gp move onto the own queue

**Files:** every file the compiler names. Expected: `crack-core/src/lib.rs` (`Data` gains the shared `queues`, `music_data()` passes it, and `Data::queue(&self, guild) -> Arc<GuildQueue>`), `commands/music_utils.rs`, `commands/music/{doplay, queue, nowplaying, skip, lyrics, grab, stop, gp/commands, gp/playback, gp/test_delivery}.rs`, `commands/playlist/add_to_playlist.rs`, `commands/{admin,utility}/debug.rs`, `handlers/{track_end, idle, metrics_sampler, guarded}.rs`, `messaging/{interface, status, pins}.rs`, `music/{queue_logged, resume, core_surface, mod}.rs`, `economy/walk_on.rs`, `poise_ext.rs`, `crack-web/src/*`, `crack-gp/src/*`.

**Interfaces:**
- Consumes: Task 4's API.
- Produces: the workspace compiles and every test passes.

**Rules for the move:**
- Production `Data` builds `Queues::new(SongbirdPlayer::factory(songbird.clone(), http_client.clone()))`; the test `Data` (wherever `DataInner::default()` or the test constructor lives) uses `FakePlayer::factory()` when built under `cfg(test)`, and crack-core's `Cargo.toml` already enables crack-music's `test-support` for tests (add it to `[dev-dependencies]` if not).
- A reader that did `playing::X(&call)` does `data.queue(guild_id).X()`. Where the function has no `Data` but has a `MusicData`, use `music.queues.get(guild)`. Do not add a `Data` parameter to a function that can take `&GuildQueue` instead.
- Code that locked the `Call` only to read the queue (`queued(&handler)`, `has_current(&handler)`) stops locking it.
- `set_global_handlers` (`commands/music_utils.rs`): after `handler.remove_all_global_events()`, `queue.clear_listeners()` then `queue.add_listener(Arc::new(TrackEndHandler { .. }))`. `/queue` adds its `ModifyQueueHandler` with `add_listener`.
- `handlers/track_end.rs`: `without_themes` and its tests are deleted (the queue's listener never hears a theme). The handler's order of work is unchanged: metrics, forget skip votes, the `/gp` early return, autopause, the failure notice, autoplay, the status message. `ModifyQueueHandler` keeps setting the volume after each end, through `queue::set_current_volume`.
- Autoplay and `/play`'s direct path pass the `PlaySource` they get from `get_track_source_and_metadata`; nothing in crack-core builds a songbird `Input` for the queue. `walk_on.rs` passes `PlaySource::url(url)` to `new_track` (the link is validated by `ytdl_for_url` first, as now).
- `music/resume.rs`: the snapshot is written from `queue.view_and_playback()`; restore keeps its sequence (enqueue all, `seek_current`, pause) and its rule that a failed seek plays from the start.
- Tests: setup changes only. A test that needs a track to end calls `fake_player(..).finish(id, ..)` and awaits `queue.settled()`. A test whose only subject was songbird wiring that no longer exists is deleted and listed in the report.

- [ ] **Step 1:** `cargo check --workspace --all-targets --locked 2>&1 | grep -c "^error"` — record the starting count in the report.
- [ ] **Step 2:** Work the errors down crate by crate: crack-core lib, then its tests, then crack-web, crack-gp, the `cracktunes` binary.
- [ ] **Step 3:** Add `crack-core/src/handlers/track_end.rs` test `an_ended_track_reaches_the_handler_through_the_queue`: a test `Data`, enqueue two tracks through `queue_logged` or the primitives, `fake_player.finish(first)`, `settled()`, assert the handler's observable effect that existing tests already use (a skip vote forgotten, or the metrics counter) and that `data.queue(guild).current()` is the second.
- [ ] **Step 4:** Run the whole suite: `cargo test --workspace --locked` (DB tests need the `pg` container; `DATABASE_URL` as in `.superpowers/tmp/` scripts from step 1). All pass. `cargo clippy --workspace --all-targets --locked -- -D warnings`.
- [ ] **Step 5:** `grep -rn "\.lock()\.await" crack-core/src crack-web/src crack-gp/src --include=*.rs | grep -v "^.*://"`: for each remaining `Call` lock, confirm no queue reader that locks the call (`queue.view()`, `view_and_playback()`) is awaited while it is held; list the sites checked in the report.
- [ ] **Step 6: Commit** `the bot reads and drives the own queue`.

---

### Task 6: Shrink the lint, drop songbird's queue feature, bump to v0.51.0

**Files:**
- Modify: `clippy.toml`, `Cargo.toml` (workspace songbird features; workspace version), `Cargo.lock`, `CHANGELOG.md`, every file whose `#[expect]` no longer fires
- Test: none new

- [ ] **Step 1:** Remove `"builtin-queue"` from the songbird feature list in the workspace `Cargo.toml`. `cargo check --workspace --all-targets --locked` must still pass (update the lock with `cargo check --offline` only if cargo asks; only workspace entries may change). If the fork does not compile without the feature, restore it, say so in the report, and keep the `Driver::queue` ban.
- [ ] **Step 2:** `clippy.toml`: delete `disallowed-methods` entries whose paths no longer exist (`songbird::driver::Driver::queue`, `enqueue*` on `Driver`/`Call`) or that guard nothing now (`crack_music::music::playing::PlayingTrack::stop` stays: its two `#[expect]` sites in crack-core still state why a clip or theme is stopped unaudited). Rewrite the `disallowed-types` comment: the one allowed module is `crack-music/src/music/songbird_player.rs`.
- [ ] **Step 3:** Run clippy for the workspace. Every `unfulfilled_lint_expectations` warning is a module-level or item-level `#[expect]` to delete. After this, `grep -rn "disallowed_types" --include=*.rs crack-*/src cracktunes/src` shows `songbird_player.rs` for the songbird track types, plus only the serenity-builder expects that were there before step 1. List every remaining `#[expect(clippy::disallowed_methods)]` that names a songbird method outside `songbird_player.rs` in the report, with its reason.
- [ ] **Step 4:** Delete what nothing uses now: `grep` for `TrackData`, `QueueAdapter`, `songbird_queue`, `view_of`, `entry_of`, `playback_of`, `without_themes`; remove dead code the compiler or grep confirms.
- [ ] **Step 5:** Workspace version `0.50.0` → `0.51.0` in `Cargo.toml` and wherever step 1's bump touched (`git show 05b96696 --stat | grep -i "toml\|lock"`); `Cargo.lock` follows (workspace version lines only). `CHANGELOG.md`: rename nothing; add above v0.50.0:

```markdown
## v0.51.0 (2026-12-08)

### Internal
- The bot keeps each server's queue itself and gives songbird one track at a
  time, with the next one prepared. songbird's own queue is no longer used.
  Second step toward #398; no change in behaviour is intended.
- A track removed from the queue before it played no longer counts as an
  ended track in the metrics.
```

- [ ] **Step 6:** Full gate: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`.
- [ ] **Step 7: Commit** `v0.51.0: the queue is ours; songbird plays one track at a time`.
