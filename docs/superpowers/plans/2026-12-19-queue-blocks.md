# Queue blocks, immediate `/play`, round-robin — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every queued track belongs to a block; `/play` reserves a place and replies at once; a per-guild play mode adds round-robin by person.

**Architecture:** `GuildQueue` keeps its one `VecDeque<Item>` (storage order). Each item carries a block id; blocks are records beside the list. Readers and index-taking changes work in *play order*, which equals storage order in `linear` and is computed per owner lane in `round_robin`. A pending item holds a place with no link until a `Reservation` fills it.

**Tech Stack:** Rust workspace (crack-music, crack-core, crack-guild), tokio, poise/serenity, sqlx (Postgres, offline `.sqlx/`), nextest.

**Spec:** `docs/superpowers/specs/2026-12-19-queue-blocks-design.md`. Read it first, including "Rulings after the builder check". Where this plan and the spec disagree, the spec wins; report the disagreement.

## Global Constraints

- Branch `feat/queue-blocks`. Commit after each task. Every commit message ends with exactly this trailer and no other `Co-Authored-By` line:
  `Co-Authored-By: Claude & Lothrop (cycle.five@proton.me)`
- Build env for every cargo command: `CARGO_TARGET_DIR=/home/lothrop/.cache/cargo-target-bfd AWS_LC_SYS_USE_SYSTEM=0`.
- Before each commit: `cargo +nightly fmt --all`, `cargo clippy --all --all-targets -- -D warnings`, `python3 scripts/check_waivers.py`.
- Typed serde only: never `serde_json::json!` or `serde_json::Value` for data we own.
- crack-music must not depend on crack-core.
- All user-visible output goes through `messaging::courier`; raw sends are clippy-banned.
- Queue mutators outside `music::ops` are banned by `clippy.toml` ("orchestrate through music::ops"); new mutators join that list and get an `ops` wrapper.
- Discord-only glue that cannot be unit tested carries `#[cfg_attr(test, mutants::skip)]` with a `//` reason directly above it.
- A new migration is copied byte-for-byte into `crack-core/test_migrations/`; changed queries need `.sqlx/` regenerated with `scripts/sqlx_sync.py`.
- `linear` guilds must observe nothing new except blocks existing: existing tests stay green, edited only where a signature they call changed.
- Doc comments in plain prose; 🪤 for traps, 🔑 for key points, as the surrounding code does.
- Changelog entries go under `## Unreleased` in `CHANGELOG.md` (Task 9 renames it).
- Played history cap: 200 tracks per guild. Owner for requester-less tracks: `Requester::Auto`.

## Review Focus

1. A pending entry removed (`/remove`, `/skip`, `/stop`) while its resolve is still running: the later fill returns `false`, nothing is re-inserted, nothing is left in `departing`. (Task 4)
2. Switching the mode with a queue in progress: storage is not reordered, the current track keeps playing, and the prepared "next" is re-chosen. (Task 3)
3. `/skip n` and `/remove a-b` with ranges past the end in `round_robin`: they act on play-order positions and clamp, as in `linear`. (Task 3)
4. A playlist chunk arriving after every earlier track of its block has already played or been removed: `append_to` still adds the tracks, at the storage end. (Task 1)
5. A saved queue written before this change (no block fields) restores as one block per track, in the same order. (Task 8)

---

### Task 1: Blocks in storage

**Files:**
- Modify: `crack-music/src/music/guild_queue.rs`, `crack-music/src/music/view.rs`, `crack-music/src/music/queue.rs`
- Test: `guild_queue.rs` test module

**Interfaces — produces:**
```rust
// view.rs
pub struct BlockView { pub id: Uuid, pub owner: Requester, pub label: String,
    pub loading: bool, pub played: Vec<QueueEntry>, pub remaining: Vec<Uuid> }
// guild_queue.rs
pub struct NewBlock { pub owner: Requester, pub label: String, pub loading: bool }
impl NewBlock { pub fn of(entries: &[NewEntry]) -> Self } // owner: first entry's requester or Auto; label: first title, else its url, else "track"; loading: false
impl GuildQueue {
    pub(crate) fn push_back(&self, block: NewBlock, new: Vec<NewEntry>) -> (Uuid, Vec<QueueEntry>);
    pub(crate) fn insert_at(&self, index: usize, block: NewBlock, new: Vec<NewEntry>) -> (Uuid, Vec<QueueEntry>);
    pub(crate) fn append_to(&self, block: Uuid, new: Vec<NewEntry>) -> Vec<QueueEntry>;
    pub(crate) fn finish_block(&self, block: Uuid);   // loading = false
    pub fn blocks(&self) -> Vec<BlockView>;            // in order of first remaining item; blocks with none last
    pub fn block_of(&self, entry: Uuid) -> Option<Uuid>;
}
```
`Item` gains `block: Uuid`. `State` gains `blocks: HashMap<Uuid, Block>` (or an ordered map; builder's choice). `queue.rs` callers pass `NewBlock::of(&built)`; `enqueue_resolved_tracks_at` makes one block for the whole call (first insert creates it, later ones use `append_to`-equivalent placement at the indexed position — keep today's resulting order).

- [ ] **Step 1: Failing tests** in `guild_queue.rs`:
  - `one_insert_makes_one_block`: push 3 entries → `blocks().len() == 1`, `remaining` is the 3 ids in order, `loading == false`.
  - `two_inserts_make_two_blocks`.
  - `append_to_follows_the_blocks_last_item`: push block P (p1,p2, loading), push block S (s1), `append_to(P, [p3])` → `entries()` ids are p1,p2,p3,s1.
  - `append_to_a_block_with_nothing_left_goes_to_the_end`: P's items all removed, P still loading → `append_to(P,[p3])` puts p3 last and P's `remaining == [p3]`.
  - `append_to_an_unknown_block_makes_a_new_block_at_the_end` (returns the entries; never drops tracks).
  - `a_finished_empty_block_is_dropped`: block not loading, items removed, nothing played → absent from `blocks()`.
  - `the_player_sees_the_same_commands_as_before`: reuse an existing play/prepare assertion with the new signature.
- [ ] **Step 2:** Run `cargo nextest run -p crack-music guild_queue` — the new tests fail to compile or fail.
- [ ] **Step 3:** Implement. `take_out` and `on_event(Ended)` call a single `forget_if_done(block)` that applies the drop rule (not loading, no remaining items, no played tracks).
- [ ] **Step 4:** Update every caller in `queue.rs` and tests to the new signatures; `cargo nextest run -p crack-music` and `-p crack-core` pass.
- [ ] **Step 5:** Commit `queue: every track belongs to a block`.

### Task 2: Played history and stepping back

**Files:** Modify `crack-music/src/music/guild_queue.rs`; Test: same file.

**Interfaces — consumes:** Task 1. **Produces:**
```rust
impl GuildQueue { pub(crate) fn previous(&self) -> Option<QueueEntry>; }
pub const PLAYED_CAP: usize = 200;
```
`Block.played: Vec<Played>` where `Played { entry: QueueEntry, link: PlayLink }`.

Rule (spec ruling 1): a track is recorded when the queue handles the player's `Ended` for it and the ending is a natural end or a skip of the current, ready entry. Not recorded: an errored ending, an upcoming entry removed, anything leaving through `stop_all`. Decide skip-vs-stop by marking the departing entry at the call site (`skip_current` marks it "skipped"; `stop_all` and `remove` of the current do not), not by guessing from the ending.

- [ ] **Step 1: Failing tests:**
  - `a_finished_track_is_kept_on_its_block`: play a,b; `player.finish(a)` → block's `played` is `[a]`, `remaining` is `[b]`.
  - `a_skipped_track_is_kept`; `a_failed_track_is_not_kept` (`player.fail`); `a_stopped_queue_keeps_nothing_new`.
  - `history_is_capped_across_the_queue`: finish 205 single-track blocks → total played across `blocks()` is 200 and the 5 oldest are gone.
  - `previous_brings_back_the_blocks_last_played`: block [a,b,c], a finished, b current → `previous()` returns a; `entries()` ids are a,b,c with a current; the player got `Stop(b)` then `Play(a)`; a is no longer in `played`.
  - `previous_with_no_history_is_none`.
  - `previous_falls_back_to_the_queues_most_recent`: current block has no history, another block does.
- [ ] **Step 2:** Run, see them fail.
- [ ] **Step 3:** Implement. `previous()` gives the re-inserted item a fresh `Uuid`? No: reuse the played entry's id so watchers and views stay stable; the old current is *not* put in `departing` as played (it will play again).
- [ ] **Step 4:** `cargo nextest run -p crack-music guild_queue` passes.
- [ ] **Step 5:** Commit `queue: blocks keep what they played; previous()`.

### Task 3: Play mode and round-robin order

**Files:** Create `crack-music/src/music/play_order.rs`; Modify `guild_queue.rs`, `music/mod.rs`, `queue.rs` (shuffle/move wrappers if they index storage directly); Test: `play_order.rs` and `guild_queue.rs`.

**Interfaces — produces:**
```rust
// play_order.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlayMode { #[default] Linear, RoundRobin }   // FromStr/Display: "linear", "round_robin"
/// Storage indices in play order. `owners[i]` is the lane owner of storage item i
/// (its block's owner); index 0 is current and always first.
pub fn play_order(owners: &[Requester], turns: &[Requester], mode: PlayMode) -> Vec<usize>;
// guild_queue.rs
impl GuildQueue {
    pub fn mode(&self) -> PlayMode;
    pub(crate) fn set_mode(&self, mode: PlayMode);
    pub fn stored(&self) -> Vec<QueueEntry>;          // storage order, for the snapshot
}
```
`State` gains `mode: PlayMode` and `turns: Vec<Requester>`.

Rules (spec "Round-robin order"):
- `entries()`, `view()`, `current()`, `len()` and every index parameter (`remove_at`, `move_entry`, `drain`, `insert_at`) are in play order; map index → item id → storage position before editing.
- `turns`: append an owner when it gains an item and is absent; remove it when it has no item and is not the current entry's owner.
- Advance (current ended or removed): the first entry of the play order computed *before* the current leaves moves to storage `[0]`.
- `insert_at(1, …)` in `round_robin`: storage position directly before the owner's first upcoming item (storage end if none).
- `move_entry(at, to)`: the moved item takes the block id of the entry at play-order `to` (the entry before it when `to` is past the end), and is placed in storage directly before that entry (after, at the end). Both modes.
- `shuffle_upcoming`: `Linear` as today. `RoundRobin`: for each block, permute its remaining upcoming items among the storage slots that block holds.
- `reconcile` prepares play-order `[1]`, not storage `[1]`.
- `set_mode` never reorders storage; it re-runs `reconcile` so the prepared entry is re-chosen.

- [ ] **Step 1: Failing tests** in `play_order.rs` (pure):
  - `linear_is_storage_order`.
  - `the_worked_example`: owners `[A,A,A,B,C,C]` (a1 current,a2,a3,b1,c1,c2), turns `[A,B,C]` → order `[0,3,4,1,5,2]`.
  - `after_b1_with_a_late_b2`: owners `[B,A,A,C,C,B]` (b1 current,a2,a3,c1,c2,b2), turns `[A,B,C]` → `[0,3,1,5,4,2]`.
  - `an_owner_missing_from_turns_goes_last` (defensive; never panics).
  - `one_owner_is_storage_order`.
  - `parses_and_prints`: `"round_robin".parse()`, `"linear"`, a bad value is `Err`.
- [ ] **Step 2: Failing tests** in `guild_queue.rs` (set mode `RoundRobin`, entries with requesters A/B/C):
  - `round_robin_plays_the_worked_example`: build it, finish each track, assert the `Play` ids in order a1,b1,c1,a2,c2,a3.
  - `a_newcomer_joins_the_end_of_the_round`.
  - `play_next_is_the_front_of_your_own_lane`.
  - `a_moved_track_joins_the_block_it_lands_in`: move a3 to before c2 → `block_of(a3) == block_of(c2)` and play order has a3 where c2 was; also in `Linear`.
  - `round_robin_shuffle_stays_inside_each_block`: after shuffle each block's `remaining` is a permutation of what it was and each storage slot still holds an item of the same block.
  - `linear_shuffle_is_unchanged` (existing test stays).
  - `switching_mode_keeps_storage_and_the_current_track`: `stored()` equal before and after, no `Stop`/`Play` sent, a `ForgetPrepared`+`Prepare` only if play-order `[1]` changed. (Review Focus 2)
  - `skip_and_remove_ranges_clamp_in_round_robin`: `drain(1..99)` leaves only the current; `remove_at(99)` is `None`. (Review Focus 3)
  - `an_owner_who_runs_out_then_returns_goes_to_the_end`.
- [ ] **Step 3:** Run, see them fail. **Step 4:** Implement. **Step 5:** `cargo nextest run -p crack-music` passes. **Step 6:** Commit `queue: play mode and round-robin order`.

### Task 4: Pending entries and reservations

**Files:** Modify `guild_queue.rs`, `view.rs`, `crack-music/src/music/audit.rs`, `clippy.toml`; Create `crack-music/src/music/ops/reserve.rs`; register in `ops/mod.rs`. Test: `guild_queue.rs`, `ops/reserve.rs`.

**Interfaces — produces:**
```rust
// view.rs — QueueEntry gains:
pub pending: bool,            // true: no duration, title is the request's label
// guild_queue.rs
pub enum Place { Back, Next }
pub struct Reservation { /* Arc<GuildQueue>, entry id, block id, done flag */ }
impl Reservation { pub fn id(&self) -> Uuid; pub fn block(&self) -> Uuid; }
impl Drop for Reservation   // removes the item if neither filled nor failed
impl GuildQueue {
    pub(crate) fn reserve(self: &Arc<Self>, owner: Requester, label: String, at: Place) -> Reservation;
    pub(crate) fn fill(&self, id: Uuid, new: NewEntry) -> bool;   // keeps id and place; false if gone
    pub(crate) fn fail(&self, id: Uuid) -> bool;
}
// ops/reserve.rs — the only way crack-core touches these
pub async fn reserve(guard: &QueueGuard, owner: Requester, label: String, at: Place) -> Reservation;
pub enum Filled { Queued(QueueEntry), Gone, GameInProgress }
pub async fn fill(data: &impl MusicData /* as ops::begin takes it */, actor: Actor, r: Reservation, track: QueuedTrack) -> Result<Filled, CrackedError>;
pub async fn fail(r: Reservation);
```
`Item` becomes ready (`link`, `warm`) or pending. `QueueEntry.pending` is a new field with every existing constructor setting `false` (add `QueueEntry::new(id, meta, requester)` if that shortens the churn). Audit: `Action::Reserve { label, at: AddAt }` and the existing `Action::Add` on fill.

Rules (spec "Pending entries", rulings 2 and 4):
- `reconcile` plays the first ready entry of the play order. If storage `[0]` is pending and a ready entry exists, that ready entry moves to `[0]`; the pending one stays first upcoming. All pending → no `Play`, `playing == None`, `playback()` is `None`.
- Only a ready entry is prepared.
- A pending entry never enters `departing`; removing, skipping, failing or dropping it sends no `Stop` and announces nothing, even when it is `[0]`.
- `fill` on a pending `[0]` with nothing playing triggers `Play`.
- `ops::fill` takes the lease as `PlaybackOwner::Free`; on `GameInProgress` it removes the reservation and returns `Filled::GameInProgress`.

- [ ] **Step 1: Failing tests** (`guild_queue.rs`):
  - `a_reservation_holds_its_place_and_fill_keeps_the_id`.
  - `a_pending_front_plays_nothing_until_filled`: reserve on an empty queue → no `Play`; `fill` → `Play(id)`.
  - `a_ready_track_plays_ahead_of_a_pending_front`: reserve p, push ready r → `Play(r)`; `entries()` ids are r,p; after fill p is prepared.
  - `a_pending_next_is_not_prepared`.
  - `removing_a_pending_current_announces_nothing`: no `Stop`, `departing` empty (assert via `settled()` then no `Ended` heard), queue empty.
  - `fill_after_removal_is_false_and_adds_nothing` (Review Focus 1); same after `stop_all` and after `skip_current`.
  - `dropping_an_unfilled_reservation_removes_it`; `dropping_a_filled_one_does_not`.
  - `fail_removes_and_drops_the_empty_block`.
  - `a_pending_entry_is_marked_in_the_view`: `entries()[i].pending`, title equals the label.
  - `pending_entries_take_turns_in_round_robin` (a pending entry counts in its owner's lane).
- [ ] **Step 2: Failing tests** (`ops/reserve.rs`, with `ops/test_support.rs`): `fill_records_an_add`, `fill_while_a_game_owns_playback_is_refused_and_cleans_up`.
- [ ] **Step 3:** Run, fail. **Step 4:** Implement; add `reserve`, `fill`, `fail`, `append_to`, `finish_block`, `previous`, `set_mode` to the `clippy.toml` ban list where they are reachable outside `ops`. **Step 5:** `cargo nextest run -p crack-music` and `cargo clippy --all --all-targets -- -D warnings` pass. **Step 6:** Commit `queue: pending entries and reservations`.

### Task 5: Renderers and replies read by id

**Files:** Modify `crack-core/src/commands/music/doplay.rs` (`build_play_message`, `calculate_time_until_play`, `time_until_play`), `crack-core/src/messaging/interface.rs` (queue page, now-playing cards), `crack-core/src/handlers/track_end.rs`, `crack-music/src/music/remote.rs` (`TrackSummary`), `crack-core/src/messaging/status.rs` if it renders the current entry. Test: existing test modules in those files.

**Interfaces — produces:**
```rust
// doplay.rs
pub async fn build_play_message(queue: &QueueView, playback: impl AsyncFnOnce() -> Option<Playback>,
    queued: Option<Uuid>, query_type: NewQueryType) -> CrackedMessage;
fn time_until(queue: &QueueView, playback: Option<Playback>, id: Uuid) -> Option<Duration>;
```
`queued` is the id this command added (`None` for playlists and searches, which keep today's branches). The card is "Now playing" when that id is `entries[0]`, otherwise "Queued" with `time_until`. `mode: Mode` is no longer needed for choosing the entry.

Rules:
- `time_until`: remaining time of the current entry plus the durations of entries before `id` in `queue.entries`; a pending or duration-less entry counts as zero; `None` when `id` is absent.
- A pending entry renders with its title and "loading…" in place of a duration, in the queue page, the now-playing card and the dashboard summary (`TrackSummary` gains `pending: bool`).
- `TrackEndHandler`: when the new current entry is pending, post no now-playing status and do not treat the queue as finished.

- [ ] **Step 1: Failing tests:** `time_until_sums_what_is_ahead_in_play_order` (3 entries, id is the last → remaining + middle duration); `time_until_counts_pending_as_zero`; `time_until_of_the_current_is_zero`; `the_card_is_now_playing_only_for_the_front`; `a_pending_line_says_loading` (queue page text contains `loading…` and the label); `a_pending_current_is_not_announced` (track-end decision function).
- [ ] **Step 2:** Run, fail. **Step 3:** Implement; update the existing `time_until_play_tests` to the new function. **Step 4:** `cargo nextest run -p crack-core` passes. **Step 5:** Commit `play reply and queue views read by id; pending entries shown`.

### Task 6: `/play` reserves, replies, then resolves

**Files:** Modify `crack-core/src/music/queue_logged.rs` (`queue_track_back`, `queue_track_front`, `queue_resolved_list_back`, `queue_keyword_list_back`), `crack-core/src/commands/music/doplay.rs` (`fill_search_reply`, `play_body`), `crack-core/src/messaging/message.rs` + its renderer (new `CrackedMessage::QueuedPending { label: String }`), `crack-core/src/commands/music/query_modes.rs` as needed. Test: pure functions in those files.

**Interfaces — consumes:** Task 4 `ops::reserve::{reserve, fill, fail, Filled}`, Task 5 `build_play_message(.., queued, ..)`, Task 1 `append_to`/`finish_block` through `queue.rs` wrappers `enqueue_resolved_tracks_into(guard, block, tracks, http)`.

Flow for single link, keywords, file, and the search pick (spec "`/play`", steps 1-6):
1. `queue_track_back/front` take a `&mut dyn FnMut(Uuid)`-style hook or return early data so the caller can edit the reply after the reservation exists. Simplest shape: split each into `reserve_track(ctx, query_type, at) -> Result<Reservation>` and `resolve_into(ctx, query_type, reservation) -> Result<PlayedInto>` where `enum PlayedInto { Queued(QueueEntry), Removed, GameInProgress }`.
2. Between the two, `fill_search_reply` edits the placeholder to `QueuedPending { label }`. Label: the link, the keywords, or the file name, truncated to 80 chars.
3. `resolve_into` runs today's chain unchanged (`ct_client`, `ready_query`, `rescue_on_lavalink` and its notice), then `ops::reserve::fill`. On error it calls `ops::reserve::fail` and returns the original error.
4. Result card via `build_play_message(.., Some(id), ..)`. `Removed` → `CrackedMessage::Other("That track was removed before it loaded.")`. `GameInProgress` → the existing game-in-progress error.
5. Now-playing status: posted when the filled entry is `entries[0]` after the fill (replaces `play_started_song(was_empty, ..)` for these paths; playlists keep it).

Playlists/listings, `Mode::End`: the first insert uses `push_back(NewBlock { loading: true, label: <playlist title or link>, .. })`; each later chunk appends to that block; `finish_block` runs when the loop ends, including on error (use a guard or `finally`-style block).

- [ ] **Step 1: Failing tests** (over `Data`, no Discord): `a_reserved_track_shows_in_the_queue_before_it_resolves` (reserve via the split function with a stub query → `view.entries` has a pending entry labelled with the query); `the_label_is_truncated_to_80`; `a_failed_resolve_leaves_no_entry`; `playlist_chunks_stay_together_when_another_track_arrives` (first chunk, a foreign push, second chunk → order is chunk1, chunk2, foreign); `the_playlist_block_stops_loading_after_an_error`. (Review Focus 4 is pinned in Task 1.)
- [ ] **Step 2:** Run, fail. **Step 3:** Implement. Keep `discard_on_err` semantics: an error still takes the placeholder down. **Step 4:** `cargo nextest run -p crack-core` passes; clippy clean. **Step 5:** Commit `/play reserves its place and replies before resolving`.

### Task 7: The play mode setting

**Files:** Create `migrations/<timestamp>_play_mode.sql` and the identical `crack-core/test_migrations/` copy; Modify `crack-guild/src/db/guild.rs`, `crack-guild/src/settings.rs`, `crack-guild/src/operations.rs`, `crack-core/src/guild/data_impl.rs`, `crack-core/src/music/data_impl.rs` (the `lock_queue` wrapper), `crack-core/src/commands/music/mod.rs`; Create `crack-core/src/commands/music/playmode.rs`; regenerate `.sqlx/`. Test: settings, the env function, and a db-test round trip.

**Interfaces — produces:**
```rust
// crack-music play_order.rs
pub fn default_mode_from(env: impl Fn(&str) -> Option<String>) -> PlayMode;   // QUEUE_PLAY_MODE; unset or bad → Linear, bad logs a warning
// crack-guild
async fn get_play_mode(&self, guild: GuildId) -> Option<PlayMode>;            // None: use the bot default
async fn set_play_mode(&self, guild: GuildId, mode: Option<PlayMode>) -> Result<..>;
// crack-core
pub async fn effective_play_mode(data: &Data, guild: GuildId) -> PlayMode;     // setting, else env default
```
Migration: `ALTER TABLE guild_settings ADD COLUMN IF NOT EXISTS play_mode TEXT NULL;`. Follow the `ephemeral_replies` path file by file (row struct, upsert, domain struct, eq, from-row, defaults, trait, delegation). If crack-guild cannot depend on crack-music, store and return the setting as `Option<String>` there and parse in crack-core.

- The crack-core `lock_queue` wrapper calls `guard.queue().set_mode(mode)` after taking the lease: `Linear` when the lease is `PlaybackOwner::Game`, else `effective_play_mode`.
- `/playmode [mode]`: admin-only like `/ephemeral`; choices `linear`, `round_robin`, `default`. No argument: reports the mode and whether it is the default. With one: saves, applies to the live queue, replies through `courier`.
- Read the env default once at startup into the bot's data (as `LAVALINK_ROUTE` is), not on every call.

- [ ] **Step 1: Failing tests:** `default_mode_from` — unset → `Linear`; `"round_robin"` → `RoundRobin`; `"nope"` → `Linear`; settings — `a_guild_without_a_mode_uses_the_default`, `a_guild_mode_overrides_the_default`; db-test — `play_mode_round_trips` (set `round_robin`, reload, read; set `None`, reload, read); `a_game_lease_forces_linear`.
- [ ] **Step 2:** Run, fail. **Step 3:** Implement; run `scripts/sqlx_sync.py` against a local Postgres (start one with docker; see `scripts/cracktunes.sh` for the invocation) and commit `.sqlx/`. **Step 4:** `SQLX_OFFLINE=true cargo clippy --all --all-targets -- -D warnings` and `cargo nextest run --workspace` pass (db-tests features need `DATABASE_URL`; run them if Postgres is up, otherwise say so in the report). **Step 5:** Commit `per-guild play mode setting and /playmode`.

### Task 8: Saved queue keeps blocks

**Files:** Modify `crack-music/src/db/queue_snapshot.rs`, `crack-core/src/music/resume.rs`. Test: both files.

**Interfaces — produces:** `SnapshotTrack` gains `#[serde(default)] block: Option<Uuid>`, `#[serde(default)] block_label: Option<String>`, `#[serde(default)] block_owner: Option<i64>` (same encoding as `requester`; 1 is auto).

- Save reads `queue.stored()` (storage order), skips pending entries, and fills the three fields from `blocks()`.
- Restore groups consecutive-or-not tracks by `block` id into one block each (first occurrence creates it with label and owner; later ones `append_to`); a track with no `block` becomes its own block. Order of tracks is the saved order.
- Correct the doc comment on `QueueSnapshot.tracks`: storage order, `[0]` current.

- [ ] **Step 1: Failing tests:** `an_old_row_without_block_fields_loads` (JSON literal without the fields → `block == None`); `old_rows_restore_as_one_block_per_track_in_order` (Review Focus 5); `blocks_survive_a_round_trip` (two blocks, interleaved in storage → same `block_of` grouping and same storage order after restore); `pending_entries_are_not_saved`.
- [ ] **Step 2:** Run, fail. **Step 3:** Implement. **Step 4:** `cargo nextest run -p crack-music -p crack-core` passes. **Step 5:** Commit `saved queue keeps blocks`.

### Task 9: Release notes and version

**Files:** `CHANGELOG.md`, `Cargo.toml` (workspace version `0.53.2` → `0.54.0`), `Cargo.lock`, `README.md` or the env docs where `LAVALINK_ROUTE` is documented.

- [ ] **Step 1:** Changelog under `## v0.54.0 (2026-12-19)`: Added — blocks; `/play` replies at once with a loading entry; `round_robin` play mode, `/playmode`, `QUEUE_PLAY_MODE`; Changed — playlist chunks stay together; a moved track joins the block it lands in; round-robin shuffle stays within blocks; Notes — one migration (`play_mode`), run before the bot starts.
- [ ] **Step 2:** Bump the version; `cargo update -w`; document `QUEUE_PLAY_MODE` beside `LAVALINK_ROUTE`.
- [ ] **Step 3:** `python3 scripts/check_changelog.py` reports `0 problem(s)`; full `cargo nextest run --workspace` and clippy pass.
- [ ] **Step 4:** Commit `v0.54.0`.
