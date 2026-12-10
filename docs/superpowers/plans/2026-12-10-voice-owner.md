# Voice Connection Owner Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make one crack-music module the only code that names songbird's `Call` and `Songbird`, so no other code can hold the call lock across a wait.

**Architecture:** A new `music::voice` module holds `Voices` (the process) and `Voice` (one server, addressed by guild id, never storing a `Call`). Everything inside it is built on one private primitive: lock, run a non-`async` closure, unlock. The queue lease reads the voice channel itself when it records, so the queue primitives, `music::ops` and the add path stop taking a call. `clippy.toml` then bans the two types everywhere else.

**Tech Stack:** Rust, tokio, serenity (next), poise, the CycleFive songbird fork (rev `f0782811`), clippy `disallowed-types` / `disallowed-methods`.

**Spec:** `docs/superpowers/specs/2026-12-10-voice-owner-design.md`. Read it first; it is the authority where this plan is silent or wrong.

## Global Constraints

- A user sees no change. No message text, command, or reply changes.
- No method may return a lock guard, an `Arc<Mutex<Call>>`, or offer a public "run this closure on the call".
- No `.await` while the call lock is held, except songbird's own `join`, `deafen` and `leave` inside the voice module.
- The bodies of `join_deafened`, `join_permitted` and `disconnect` move unchanged, comments included; their tests move with them and keep their assertions.
- No timeout on taking the call lock.
- Reads return serenity's `ChannelId`/`GuildId`, never songbird's id types.
- Every task ends with the workspace building, its tests passing, and clippy clean. Never weaken or delete an existing assertion to get there; if one cannot hold, stop and report.
- Rust rules: explicit imports (no globs outside test modules); `#[expect(.., reason = "..")]`, never `#[allow]`; no `serde_json::json!` or `Value`; never `cargo update`; always `--locked`.
- Run cargo only like this (memory cap; the shared target dir):
  `systemd-run --user --scope --quiet -p MemoryMax=12G -p MemorySwapMax=0 -p OOMPolicy=continue -- bash -c 'AWS_LC_SYS_USE_SYSTEM=0 CARGO_TARGET_DIR=/home/lothrop/.cache/cargo-target-ownq cargo <args>'`
  Below, `CARGO test …` and `CARGO clippy …` mean that wrapper. Never run `cargo clean`.
- Clippy: `CARGO clippy --locked --workspace --all-targets -- -D warnings` (if `.github/workflows/lint.yml` uses other flags, use those).
- No test may touch the network.
- Commits: `git add` the named files only (never `-A`). Every commit message ends with exactly this trailer and no other `Co-Authored-By` line:
  `Co-Authored-By: Claude & Lothrop (cycle.five@proton.me)`
- Do not push, open a pull request, or tag.

## Review Focus

1. **A leave must still record the channel it left.** `disconnect` reads the channel before the call is removed; the `Leave` audit row carries it. (Test in Task 5.)
2. **A player that never answers must not block a voice read.** With a player whose `seek` never returns, `voice.channel()` for the same guild returns at once. (Test in Task 1 and Task 5.)
3. **Not connected refuses before anything changes.** `ops::begin` returns `OpRefused::NotConnected` and the queue is untouched. (Test in Task 3.)
4. **Kicked, then `/play`.** After `disconnect` on a registered but unconnected call, `voice.state()` is `Absent`, so the next join starts clean. (Existing `disconnect.rs` and `music_utils.rs` tests, moved in Task 5.)
5. **Rejoining does not stack handlers.** `replace_handlers` clears before it adds, under one lock. (Test in Task 1.)

## File Structure

- Create `crack-music/src/music/voice/mod.rs`: `Voices`, `Voice`, `VoiceState`, the lock primitive, reads, handlers, driver access, test fixtures. The only module with `#[expect(clippy::disallowed_types)]` for `Call`/`Songbird` once Task 6 lands.
- Create `crack-music/src/music/voice/join.rs` (Task 5): `join_permitted`, with the raw two-stage join private to `voice`.
- Create `crack-music/src/music/voice/leave.rs` (Task 5): `disconnect`, with the raw leave private to `voice`. `music/disconnect.rs` becomes a re-export.
- `crack-music/src/music/connected.rs`: `connected_call` is deleted in Task 5; `get_voice_channel_for_user` stays.
- Everything else is modification, listed per task.

---

### Task 1: The owner, with reads, handlers and driver access

**Files:**
- Create: `crack-music/src/music/voice/mod.rs`
- Modify: `crack-music/src/music/mod.rs` (`pub mod voice;`, `MusicData.voices`), `crack-music/src/music/ops/test_support.rs` (`test_music_data`), `crack-core/src/lib.rs` (`DataInner.voices`, `music_data()`, `Default`, `with_songbird` → `with_voices`), `crack-core/src/config.rs:327,420`

**Interfaces:**
- Consumes: `songbird::{Call, Songbird, Config, Event, EventHandler, driver::Driver}`, `music::songbird_player::add_guarded_global` (move its body here; leave a thin forwarder there until Task 5), `ops::test_support::{lasting_scheduler, standalone_call}`.
- Produces:

```rust
#[derive(Clone)] pub struct Voices { /* Manager(Arc<Songbird>) | test-only Offline */ }
#[derive(Clone)] pub struct Voice  { /* Voices + GuildId; never a Call */ }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceState {
    /// songbird holds no call for this guild.
    Absent,
    /// A call is registered with no complete connection (a join that only
    /// started, or failed). The channel is the one it was joining, if any.
    Unconnected(Option<ChannelId>),
    Connected(ChannelId),
}

impl Voices {
    pub fn new(config: songbird::Config) -> Self;              // Songbird::serenity_from_config
    pub fn of(&self, guild: GuildId) -> Voice;
    /// Every guild songbird holds a call for, one lock per call, no lock kept.
    pub async fn snapshot(&self) -> Vec<(GuildId, VoiceState)>;
    /// TEMPORARY, removed in Task 6: the manager, for sites not yet migrated
    /// and for serenity's `.voice_manager(..)`.
    pub fn songbird(&self) -> Arc<Songbird>;
    #[cfg(any(test, feature = "test-support"))] pub fn offline() -> Self;                 // one standalone call, every guild
    #[cfg(any(test, feature = "test-support"))] pub fn offline_in(channel: ChannelId) -> Self; // same, reports Connected(channel)
    #[cfg(any(test, feature = "test-support"))] pub fn register(&self, guild: GuildId);  // manager-backed only: get_or_insert
}

impl Voice {
    pub fn guild(&self) -> GuildId;
    pub async fn state(&self) -> VoiceState;
    /// `Some` only when the connection is complete.
    pub async fn channel(&self) -> Option<ChannelId>;
    /// Guarded against panics. `false` if no call is registered.
    pub async fn add_handler<H: EventHandler + 'static>(&self, event: Event, handler: H) -> bool;
    /// Remove every voice-wide handler, then add these, under one lock.
    pub async fn replace_handlers(&self, handlers: Vec<(Event, Box<dyn EventHandler>)>) -> bool;
    /// For the songbird player and the theme only. `None` if no call is registered.
    pub(in crate::music) async fn on_driver<R>(&self, f: impl FnOnce(&mut Driver) -> R) -> Option<R>;
}
```

  `Connected` means `current_connection().is_some()` and a channel, exactly the test `connected_call` makes today (`connected.rs:38-51`). The private primitive is `async fn with<R>(&self, f: impl FnOnce(&mut Call) -> R) -> Option<R>`; nothing else in the module locks. `MusicData.voices: Voices` and `Data.voices: Voices` are added; the existing `songbird` fields stay until Task 6 and must be the same manager (`voices.songbird()`).

- [ ] **Step 1: Write the failing tests** in `voice/mod.rs` (`#[cfg(test)] mod tests`):

```rust
#[tokio::test] async fn an_unregistered_guild_is_absent() {
    let voices = Voices::new(songbird::Config::default());
    let v = voices.of(GuildId::new(5));
    assert_eq!(v.state().await, VoiceState::Absent);
    assert_eq!(v.channel().await, None);
    assert!(!v.add_handler(Event::Periodic(Duration::from_secs(60), None), Nop).await);
    assert_eq!(v.on_driver(|_| 1).await, None);
}
#[tokio::test] async fn a_registered_call_with_no_connection_is_not_connected() {
    let voices = Voices::new(songbird::Config::default());
    voices.register(GuildId::new(5));
    assert_eq!(voices.of(GuildId::new(5)).state().await, VoiceState::Unconnected(None));
    assert_eq!(voices.of(GuildId::new(5)).channel().await, None);
    assert_eq!(voices.snapshot().await, vec![(GuildId::new(5), VoiceState::Unconnected(None))]);
}
#[tokio::test] async fn an_offline_voice_reports_the_channel_it_was_given() {
    let v = Voices::offline_in(ChannelId::new(9)).of(GuildId::new(1));
    assert_eq!(v.state().await, VoiceState::Connected(ChannelId::new(9)));
    assert_eq!(v.channel().await, Some(ChannelId::new(9)));
    assert_eq!(Voices::offline().of(GuildId::new(1)).channel().await, None);
}
#[tokio::test] async fn replacing_handlers_clears_before_it_adds() {
    let v = Voices::offline().of(GuildId::new(1));
    assert!(v.add_handler(Event::Periodic(Duration::from_secs(60), None), Nop).await);
    assert!(v.replace_handlers(vec![]).await);
    let absent = Voices::new(songbird::Config::default()).of(GuildId::new(5));
    assert!(!absent.replace_handlers(vec![]).await);
    // The implementation must call `remove_all_global_events` and the adds
    // inside ONE use of the lock primitive; the task reviewer checks this by
    // reading, since songbird exposes no handler count.
}
#[tokio::test] async fn a_voice_read_does_not_wait_for_a_stuck_reader_of_the_player() {
    // Review Focus 2: spawn a task that awaits `std::future::pending` (a
    // player that never answers) after using `on_driver`; then
    // `tokio::time::timeout(Duration::from_millis(200), v.channel())` is Ok.
}
#[tokio::test] async fn on_driver_runs_on_a_registered_call() {
    assert_eq!(Voices::offline().of(GuildId::new(1)).on_driver(|_| 7).await, Some(7));
}
```

- [ ] **Step 2: Run** `CARGO test --locked -p crack-music voice::` — expected: does not compile (`voice` not found).
- [ ] **Step 3: Implement** `voice/mod.rs` to the Interfaces above. The offline variant builds its call with `lasting_scheduler()` then `standalone_call` (keep the 🪤 comment from `test_support.rs`).
- [ ] **Step 4: Wire it in.** `MusicData` and `DataInner` gain `voices`; `config.rs:327` builds `Voices::new(songbird_config())` and takes the manager from `voices.songbird()` for `.voice_manager(..)` and the existing `songbird` fields; `Data::default` and `test_music_data()` do the same. Rename `with_songbird` to `with_voices(&self, voices: Voices)` (both at `lib.rs:450` and `:835`), setting both fields. `lib.rs:982`'s assertion becomes: the two `songbird` Arcs are still `ptr_eq`, and `music.voices.songbird()` is `ptr_eq` with them.
- [ ] **Step 5: Run** `CARGO test --locked -p crack-music voice::` and `CARGO test --locked -p crack-core --lib music_data` — expected: PASS. Then the clippy command — expected: clean.
- [ ] **Step 6: Commit** `voice: one owner type for the voice connection (reads, handlers, driver access)`.

---

### Task 2: The lease records the channel; the queue primitives take no call

**Files:**
- Modify: `crack-music/src/music/lease.rs` (`QueueGuard`), `crack-music/src/music/mod.rs` (`lock_queue`), `crack-music/src/music/queue.rs`, `crack-music/src/music/guild_queue.rs` (`Queues::new`, `GuildQueue::new`, `view`), `crack-music/src/music/ops/{edit,playback,skip,end,add,test_support}.rs`, `crack-music/src/music/remote.rs`
- Modify (callers): `crack-core/src/handlers/track_end.rs`, `crack-core/src/music/{resume,queue_logged}.rs`, `crack-core/src/commands/music/gp/{commands,playback}.rs`, `crack-core/src/economy/walk_on.rs` if it calls a primitive, `crack-core/src/{config,lib}.rs` (`Queues::new`)

**Interfaces:**
- Consumes: `Voices`, `Voice::channel` (Task 1).
- Produces:
  - `QueueGuard` holds a `Voice`. `pub async fn record(&self, action: Action)` reads `voice.channel().await` itself. `pub fn voice(&self) -> &Voice`.
  - `Queues::new(voices: Voices, factory: PlayerFactory)`; `Queues::fake()` uses `Voices::offline()`. `GuildQueue::new(guild, voice: Voice, factory)`; `GuildQueue::view()` reads `self.voice.channel().await` with no timeout wrapper.
  - In `music::queue`, every function loses its `call: &Arc<Mutex<Call>>` / `handler: &Call` / `handler: &MutexGuard<'_, Call>` parameter and is `async` if it records: `queue_resolved_track_back`, `enqueue_resolved_tracks_back`, `enqueue_resolved_tracks_at`, `enqueue_resolved_track_next`, `queue_track_ready_front`, `_queue_track_ready_back`, `enqueue_playing_back`, `enqueue_input_back`, `clear_from`, `drain_after_current`, `shuffle_behind_current`, `move_track`, `move_track_by_id`, `remove_at`, `remove_by_id`, `stop_queue`, `pause_queue`, `resume_queue`, `force_skip_top_track`. Other parameters, return types and audit actions are unchanged. `voice_of` is deleted; views are built with the channel from `guard.voice().channel().await`.
  - `test_support::test_music_data_in(channel: ChannelId) -> MusicData`: as `test_music_data`, with one `Voices::offline_in(channel)` shared by `voices` and `queues`. `test_music_data()` shares one `Voices::offline()` the same way.
  - `test_support::queue_on(data, n) -> Vec<Uuid>` and `queue_of(n) -> (MusicData, Vec<Uuid>, Receiver<AuditEvent>)`: the call leaves both return values.

  `music::ops` functions keep their `call` parameters in this task (Task 3 removes them); they simply stop locking it for the primitives. Callers in crack-core likewise keep whatever call variable they have and stop passing it.

- [ ] **Step 1: Write the failing test** in `queue.rs` tests:

```rust
#[tokio::test] async fn a_change_is_recorded_with_the_channel_the_lease_read() {
    let (tx, mut rx) = mpsc::channel(8);
    let data = MusicData {
        audit_tx: Some(tx),
        ..test_music_data_in(ChannelId::new(9))
    };
    let ids = queue_on(&data, 2).await;
    let g = guard(&data).await;
    remove_at(&g, 1).await;
    let events: Vec<AuditEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert!(events.iter().all(|e| e.voice_channel == Some(ChannelId::new(9))));
    assert!(matches!(events.last().unwrap().action, Action::Remove { .. }));
    assert_eq!(g.queue().view().await.channel, Some(ChannelId::new(9)));
    let _ = ids;
}
```

- [ ] **Step 2: Run** `CARGO test --locked -p crack-music a_change_is_recorded` — expected: does not compile.
- [ ] **Step 3: Implement** the Interfaces. `lock_queue` gives the guard `self.voices.of(guild)`. Delete the `🔑 The primitives that take &Call…` module comment in `queue.rs` and replace it with one line: the primitives edit the list and record; they never wait on the player.
- [ ] **Step 4: Fix every caller** until the workspace builds. Where a caller locked the call only to pass `&handler` to a primitive (`ops/playback.rs:92,118`, `ops/skip.rs:72`, `ops/end.rs:45`, `ops/edit.rs:89,164,194,238`, `track_end.rs:173`, `resume.rs:250`, `gp/commands.rs:463,718,856,976`, `gp/playback.rs:202`), delete the lock.
- [ ] **Step 5: Run** `CARGO test --locked -p crack-music` and `CARGO test --locked -p crack-core --lib` — expected: PASS, with every existing audit assertion unchanged. Then clippy — clean (unused-variable warnings for now-unused `call` parameters are fixed by prefixing `_`, to be removed in Tasks 3–4).
- [ ] **Step 6: Commit** `queue: the lease records the voice channel; primitives take no call`.

---

### Task 3: `music::ops`, the surface and the player interface carry no call

**Files:**
- Modify: `crack-music/src/music/ops/{mod,playback,skip,end,edit,add,test_support}.rs`, `crack-music/src/music/{surface,remote,player,guild_queue,songbird_player}.rs`
- Modify (callers): `crack-core/src/music/core_surface.rs`, `crack-core/src/messaging/{status,interface}.rs`, and every crack-core caller of an op or of `Done::into_parts`

**Interfaces:**
- Consumes: Task 2.
- Produces:
  - `pub(crate) async fn begin(cx: &OpCx) -> Result<QueueGuard, OpRefused>`: lease first, then `NotConnected` unless `guard.voice().channel().await.is_some()`.
  - Every `*_on(g: &QueueGuard, ..)` loses its `call` parameter (`pause_on`, `resume_on`, `skip_on`, `stop_on`, the `edit.rs` and `add.rs` ones, `remote::run_control`).
  - `Done<T> { outcome, settle, connected: bool }`; `into_parts(self) -> (T, Settle, bool)`; `Settle::after(self, cx, connected: bool, anchor)`; `Settle::now(self, cx, connected: bool)`.
  - `Surface::settle(&self, settle: Settle, cx: &OpCx, connected: bool, anchor: Option<(GenericChannelId, MessageId)>)`; `status::buttons_switched(.., connected: bool)`. `connected` is `true` wherever `Some(call)` was passed and `false` wherever `None` was.
  - `Player::voice_channel` is removed from the trait and from every implementer (`player.rs:126,370`, `ops/playback.rs:402`, `guild_queue.rs:1313`, `songbird_player.rs:876`). `FakePlayer`'s `channel` state goes; tests that set it use `Voices::offline_in`.
  - `test_support::cx_without_call` is renamed `cx_offline`.

- [ ] **Step 1: Write the failing test** in `ops/mod.rs` tests (Review Focus 3):

```rust
#[tokio::test] async fn begin_refuses_when_not_connected_and_changes_nothing() {
    let data = test_music_data();                 // Voices::offline(): no channel
    let ids = queue_on(&data, 2).await;
    let cx = OpCx { data: data.clone(), ..cx_offline() };
    assert!(matches!(begin(&cx).await, Err(OpRefused::NotConnected)));
    assert!(matches!(crate::music::ops::stop(&cx).await, Err(OpRefused::NotConnected)));
    assert_eq!(ids_of(&data).await, ids);
}
#[tokio::test] async fn begin_refuses_a_game_before_it_asks_about_voice() {
    // keep the existing lease-first assertion: GameInProgress, not NotConnected.
}
```

- [ ] **Step 2: Run** `CARGO test --locked -p crack-music begin_refuses` — expected: does not compile.
- [ ] **Step 3: Implement** the Interfaces; update the existing `settle_goes_through_the_surface` tests to pass and assert the flag (`true` where they passed a call, `false` where `None`).
- [ ] **Step 4: Fix callers** in crack-core until the workspace builds.
- [ ] **Step 5: Run** both test commands and clippy — expected: PASS and clean.
- [ ] **Step 6: Commit** `ops: begin returns the lease alone; Done, Settle and the surface carry a flag, not a call`.

---

### Task 4: crack-core stops passing a call around

**Files:**
- Modify: `crack-core/src/music/{query_modes,queue_logged,context,resume}.rs`, `crack-core/src/commands/music/{doplay,summon,skip,queue,np_buttons}.rs`, `crack-core/src/commands/music/gp/{commands,playback}.rs`, `crack-core/src/commands/playlist/add_to_playlist.rs`, `crack-core/src/commands/{music_utils.rs,utility/debug.rs,admin/debug.rs,admin/random_mute_lol.rs,admin/defend.rs}`, `crack-core/src/handlers/{track_end,metrics_sampler}.rs`, `crack-core/src/poise_ext.rs`, `crack-core/src/economy/walk_on.rs` (reads only), `crack-music/src/music/remote.rs`, `crack-music/src/music/ops/{mod,playback}.rs`

**Interfaces:**
- Consumes: Tasks 1–3.
- Produces:
  - No function, struct field or trait method in crack-core has a `call: Arc<Mutex<Call>>` (or `&`) parameter or field, except `music_utils::{join_deafened, join_permitted, do_join, set_global_handlers, set_global_handlers_with, get_call_or_join_author}` and `walk_on`'s join/theme path, which Task 5 owns.
  - `TrackEndHandler` and `GpPlayback` lose `call`; they already hold `guild_id` and `data`. `RandomMuteHandler.call` and `DefendHandler.manager` are deleted (never read).
  - `PoiseExt::get_call` and `get_call_guild_id` are replaced by `fn voice(self) -> Result<Voice, CrackedError>` (errors `NoGuildId`) and callers that need "connected" ask `voice.channel().await.ok_or(CrackedError::NotConnected)`.
  - Every remaining `connected_call(..)` whose result was only locked for `current_channel()` or tested for `is_some()` becomes `data.voices.of(guild).channel().await`; with `expect: Some(want)` it becomes `== Some(want)`.
  - `remote::bot_channel` is `data.voices.of(guild).channel().await`; `remote::active_guilds`, the save loop in `resume.rs:138-146` and `metrics_sampler::observe` read `voices.snapshot().await` (`observe(voices: &Voices, queues: &Queues)`; `connected` is `matches!(state, VoiceState::Connected(_))`; the first two keep only `Connected`).
  - `/debug` (`utility/debug.rs:80`, `admin/debug.rs:35`) reads `voice.state()`; a registered call is `!= VoiceState::Absent`.
  - `/gp end` (`gp/commands.rs:955-985`): the `match data.songbird.get(..)` goes; take the `Game` lease, `let playing = !queue.is_empty(); stop_queue(&guard).await;`. Keep the comment about the parked game; delete the one about a stranded `Call`'s tracks.

- [ ] **Step 1: Write the failing tests.** In `handlers/metrics_sampler.rs` tests: `observe(&Voices::offline_in(ChannelId::new(9)), &queues)` yields one sample with `connected == true`; with `Voices::offline()`, `connected == false`. In `music/remote.rs` tests: `bot_channel` is `Some(9)` and `None` for the same two.
- [ ] **Step 2: Run** them — expected: do not compile.
- [ ] **Step 3: Implement**, file by file, until the workspace builds. Remove the `_call` placeholders left by Task 2.
- [ ] **Step 4: Check nothing was missed:**
  `grep -rnE 'Mutex<Call>|&Call\b|&mut Call\b' --include=*.rs crack-core/src crack-music/src crack-types/src | grep -vE ':\s*//'`
  Expected: hits only in `crack-music/src/music/voice/`, `songbird_player.rs`, `connected.rs`, `disconnect.rs`, `ops/test_support.rs`, `crack-core/src/commands/music_utils.rs`, `crack-core/src/economy/walk_on.rs`, `crack-core/src/handlers/guarded.rs`, `crack-core/src/music/resume.rs` (its join), `crack-core/src/commands/music/gp_resume.rs`, `crack-types/src/lib.rs`.
- [ ] **Step 5: Run** both test commands and clippy — expected: PASS and clean.
- [ ] **Step 6: Commit** `core: commands, handlers and the add path ask the voice owner instead of carrying a call`.

---

### Task 5: Join, leave, handlers and the driver move behind the owner

**Files:**
- Create: `crack-music/src/music/voice/join.rs`, `crack-music/src/music/voice/leave.rs`
- Modify: `crack-music/src/music/{disconnect.rs,connected.rs,songbird_player.rs,queue.rs,ops/end.rs,ops/test_support.rs}`, `crack-core/src/commands/music_utils.rs`, `crack-core/src/handlers/{guarded,idle,serenity}.rs`, `crack-core/src/economy/walk_on.rs`, `crack-core/src/music/resume.rs`, `crack-core/src/commands/music/{gp_resume.rs,gp/commands.rs,summon.rs}`, `crack-core/src/commands/admin/{defend,random_mute_lol}.rs`, `crack-core/src/lib.rs` (the player factory)

**Interfaces:**
- Consumes: Tasks 1–4.
- Produces:
  - `voice/join.rs`: `pub async fn join_permitted(data: &MusicData, permit: JoinPermit) -> Result<Voice, JoinError>`. Body is today's `music_utils::join_permitted` with `connected_call(manager, g, Some(ch))` → `voice.channel().await == Some(ch)` and `connected_call(manager, g, None).is_none()` → `voice.channel().await.is_none()`. The raw two-stage join (`join_deafened`'s body: stage 1 under the lock with `join` then `deafen`, release, await stage 2) is a private method of `Voice` in the `voice` module. Re-exported as `crate::commands::music_utils::join_permitted` so crack-core's four callers change only their arguments.
  - `voice/leave.rs`: `pub async fn disconnect(data: &MusicData, guild_id: GuildId, actor: Actor) -> Result<(), JoinError>`. The raw leave is a `voice`-private `async fn leave(&self) -> Result<Option<ChannelId>, JoinError>`: read the registered channel (connected or not), then `Songbird::remove`, return the channel read. `music::disconnect::disconnect` re-exports it.
  - `connected::connected_call` is deleted.
  - `SongbirdPlayer::for_voice(voice: Voice, http, events) -> Arc<Self>` replaces `for_guild` and `on_call`; `factory(voices: Voices, http) -> PlayerFactory`; `Source` and `fn call()` are deleted; `hand_over` is `self.voice.on_driver(|d| d.play(track)).await`.
  - `pub async fn play_theme_beside_queue(voice: &Voice, track: QueuedTrack, uuid: Uuid, volume: f32) -> PlayingTrack`: build the input first, then `on_driver`; no call registered gives the same never-started track as an unplayable link.
  - `songbird_player::add_guarded_global` and `crack_core::handlers::add_global_handler` are deleted; callers use `voice.add_handler(event, handler).await`.
  - `music_utils::set_global_handlers_with(serenity_ctx, data, guild_id, channel_id)`: read the guild settings first, then one `voice.replace_handlers(..)` (the idle handler when `timeout > 0`, else an empty list), then the queue listener as today.
  - `do_join(ctx, guild_id, channel_id) -> Result<Voice, Error>` and `get_call_or_join_author` is renamed `voice_or_join_author(ctx) -> Result<Voice, CrackedError>`.
  - `walk_on.rs`: `channel_of` is deleted; `join_for_theme` returns `Option<(Voice, ThemePlan)>`; `play` and `leave_if_idle` take `&Voice`.
  - `ops::test_support::{offline_call, standalone_call, lasting_scheduler}` are no longer `pub`; the last two live in `voice/mod.rs` as private test helpers. Tests that built a `Call` (`track_end.rs:569`, `music_utils.rs:446-492`, `disconnect.rs:80,160`, `songbird_player.rs` tests, `resume.rs:473`) use `Voices::offline()`, or `Voices::new(..)` plus `register` where the test is about a registered call.

- [ ] **Step 1: Write the failing tests.**

```rust
// voice/leave.rs — Review Focus 1 and 4
#[tokio::test] async fn a_leave_records_the_channel_it_left_and_forgets_the_call() {
    // Voices::new + register(G); queue 2 tracks; disconnect(&data, G, actor).
    // Assert: Ok; one AuditEvent with Action::Leave { discarded: 2 };
    // data.voices.of(G).state().await == VoiceState::Absent; queue empty.
    // (An unconnected registered call has no channel, so voice_channel is None
    // here; the existing disconnect.rs tests that assert a channel move over
    // unchanged.)
}
// songbird_player.rs — Review Focus 2
#[tokio::test] async fn a_track_is_handed_to_the_driver_without_keeping_the_lock() {
    // player on Voices::offline(); play a track; then
    // timeout(200ms, voice.channel()) is Ok and player.tracks_handed_to_the_call() == 1.
}
// music_utils.rs
#[tokio::test] async fn handlers_are_replaced_without_reading_settings_under_the_lock() {
    // set_global_handlers_with on Voices::offline(); while it runs, a second
    // task's voice.channel() completes within 200ms. Then the queue has
    // exactly one listener after two calls.
}
```

- [ ] **Step 2: Run** them — expected: do not compile.
- [ ] **Step 3: Move join.** Cut `join_deafened` and `join_permitted` with their comments and tests from `music_utils.rs` into `voice/` as described. The one `#[expect(clippy::disallowed_methods)]` on `Call::join` moves with it.
- [ ] **Step 4: Move leave.** Same for `disconnect`, with its tests. Update its callers (`ops/end.rs`, `handlers/idle.rs`, `handlers/serenity.rs:542`, `walk_on.rs`, the join cleanup) to drop the `manager` argument.
- [ ] **Step 5: Move driver access and handlers** (`SongbirdPlayer`, the theme, `set_global_handlers_with`, `defend.rs`, `random_mute_lol.rs`). Delete `connected_call`.
- [ ] **Step 6: Check:** the grep from Task 4 Step 4 now hits only `crack-music/src/music/voice/` and `crack-types/src/lib.rs`. `grep -rn 'songbird\b' --include=*.rs crack-core/src crack-music/src | grep -E '\.songbird\b|Arc<Songbird>'` hits only `voice/`, `config.rs`, `lib.rs` and `mod.rs` (the fields Task 6 removes).
- [ ] **Step 7: Run** both test commands and clippy — expected: PASS and clean.
- [ ] **Step 8: Commit** `voice: join, leave, handlers and the driver go through the owner`.

---

### Task 6: The lint, the leftovers, the release notes

**Files:**
- Modify: `clippy.toml`, `crack-types/src/lib.rs` (delete `SongbirdCall` and its `use`), `crack-music/src/music/{mod.rs,lease.rs,surface.rs,queue.rs,voice/mod.rs}`, `crack-core/src/{lib.rs,config.rs}`, `crack-core/src/messaging/status.rs`, `CHANGELOG.md`, `Cargo.toml` (workspace `version = "0.52.0"`), `Cargo.lock` (via a build, not `cargo update`)

**Interfaces:**
- Consumes: Tasks 1–5.
- Produces:
  - `Voices::songbird()` is deleted. `Voices::gateway(&self) -> Arc<dyn serenity::gateway::VoiceGatewayManager>` (or the concrete type the serenity builder needs, with one reasoned `#[expect]` at `config.rs`) feeds `.voice_manager(..)`. `Data.songbird` and `MusicData.songbird` are deleted.
  - `clippy.toml`:
    - `disallowed-types` gains `songbird::Call` and `songbird::Songbird`, reason: `the voice connection has one owner; ask crack_music::music::voice::{Voices, Voice}`.
    - `disallowed-methods` gains `songbird::Songbird::get_or_insert` and `songbird::Songbird::iter`, reason: `hands out a Call; ask crack_music::music::voice`.
    - The reasons on `Songbird::join`, `Songbird::join_gateway`, `Call::join`, `Call::join_gateway`, `Songbird::get`, `Songbird::remove`, `Songbird::leave`, `Call::leave`, `Driver::add_global_event` name the new functions (`voice::join_permitted`, `Voice::channel`, `voice::disconnect`, `Voice::add_handler`). The 🪤 comments above them stay, with "~17 sites hold an `Arc<Mutex<Call>>`" rewritten to past tense.
  - `voice/mod.rs` (and `join.rs`, `leave.rs`) carry the only `#![expect(clippy::disallowed_types, reason = "the voice owner: the one module that names songbird's Call and manager")]`.
  - `lease.rs`'s "Lock ordering" section is rewritten: lease first; the call lock is a leaf inside `music::voice` (nothing waits and no other lock is taken while it is held), so the order cannot be broken from outside. The stale site list goes. The "hold no Call lock" notes in `status.rs` and `surface.rs` are deleted.
  - `CHANGELOG.md`: a `## 0.52.0` entry, in the file's existing style: the voice connection has one owner; nothing user-visible; why (the 2026-12-10 gateway freeze).

- [ ] **Step 1: Turn the lint on first.** Edit `clippy.toml`, run clippy — expected: failures naming every remaining site.
- [ ] **Step 2: Fix them** per the Interfaces until clippy is clean with no new `#[expect]` outside `voice/` (the `config.rs` one above is the only permitted exception).
- [ ] **Step 3: Prove the lint bites.** Temporarily add `fn _probe(_: &songbird::Call) {}` to `crack-core/src/lib.rs`; clippy must fail on it. Remove it. Temporarily remove the `#![expect]` from `voice/mod.rs`; clippy must fail. Restore it. Report both outputs.
- [ ] **Step 4: Docs, changelog, version.** Bump the workspace version, build once so `Cargo.lock` follows.
- [ ] **Step 5: Run** `CARGO test --locked --workspace` and clippy — expected: PASS and clean.
- [ ] **Step 6: Commit** `v0.52.0: the voice connection has one owner`.
