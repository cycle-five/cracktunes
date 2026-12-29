# Portable queues, step 1: operations and slot — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every operation of the design exists and is tested, and every way of adding songs passes one gate. Nobody notices a change.

**Architecture:** The guild's list stays the only truth for songs in a server. `GuildQueue` gains `lift`, `copy`, `end_image` and `put_down`; a new pure `Shelf` holds one person's queues, and `Slots` hands it out one user at a time over a store. Composed moves live beside them and name no rule. Adding songs needs a `Turn`, which only named doors give out.

**Tech Stack:** Rust, tokio, sqlx 0.9 (offline cache), Postgres 16.

**Spec:** `docs/superpowers/specs/2026-12-29-portable-queues-design.md`

## Global Constraints

- No user-visible change in this step. Existing tests pass unedited, except for signatures.
- Lock order: a person's shelf, then one guild's queue. Never two guilds' at once. Neither is held across a lookup.
- No rule (2 minutes, limit, add or overwrite, who may sticky) appears in an operation; the limit is a value given to `Shelf`.
- `crack-music` only, except where a task names other files.
- Typed serde; no `json!`/`Value`. No globs outside tests. `#[expect(.., reason)]`, never `#[allow]`. Comments in plain short sentences, nothing about the change's history.
- Every queue change is recorded in the audit log by its primitive in `music::queue`, under a `QueueGuard`.
- A migration goes in `migrations/` and, as a copy, in `crack-core/test_migrations/`. `.sqlx/` is regenerated with `scripts/sqlx_sync.py`.

## Review Focus

- Someone lifts their queue while some of its songs are still loading: none is lost, and a late lookup puts nothing in the server.
- The first song is still loading and nothing plays: it is lifted too, and the next person's song starts.
- A song dragged into another person's block is lifted with whoever asked for it.
- The store fails while parking: the songs are back in the server, not gone.
- Two commands of one person at once, in two servers.

---

### Task 1: What a queued song is

**Files:** Create `crack-music/src/saved_song.rs` (move `SavedSong` there from `db/playlist.rs`, which re-exports it); modify `music/view.rs`, `music/guild_queue.rs`, `db/queue_snapshot.rs`, `crack-core/src/music/resume.rs`, `crack-core/src/music/queue_logged.rs` (`held_of`).

**Produces:**
```rust
/// Whose an entry is, and what may be done with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Standing { #[default] Own, Bought, Image { locked: bool }, House }   // view.rs
pub struct QueueEntry { /* + */ pub standing: Standing }
pub struct Held { /* + */ pub asked: Option<QueryType> }
impl SavedSong {                                   // + Serialize, Deserialize
    pub fn of_asked(query: &QueryType) -> Option<Self>;   // what a loading place was asked for
}
```
**Decisions:** `QueueEntry::new` gives `Own` to a user's entry and `House` to autoplay's or none. `GuildQueue::fill` keeps the place's `standing`. `Item` keeps `asked` while pending and drops it when filled. `of_asked`: `Song` as `from_hint`; `VideoLink` a link alone; `Keywords` a title alone; `NewYoutubeDl` as `from_playing`; `File`, lists and `None` give `None`. `SnapshotTrack` gains `#[serde(default)] standing`, written at shutdown and restored; old rows read as `Own`, and as `House` when the requester is autoplay.

- [ ] Tests first: `a_saved_song_survives_json`; `what_was_asked_becomes_a_song` (each variant, and `of_asked(q).query()` searches or plays the same thing); `a_filled_place_keeps_its_standing`; `an_old_snapshot_row_is_its_owners`; `a_bought_song_is_still_bought_after_a_restart`. See them fail, implement, pass, commit.

### Task 2: Lift, copy, end, put down

**Files:** `music/guild_queue.rs`, `music/queue.rs`, `music/audit.rs`, `music/audit_view.rs`, `music/ops/edit.rs`, `music/ops/mod.rs`.

**Produces** (in `music::queue`, each taking `&QueueGuard` and recording one action):
```rust
pub struct Lifted { pub songs: Vec<SavedSong>, /* no lasting link; stayed */ pub stayed: usize }
pub async fn lift(guard: &QueueGuard, owner: UserId) -> Lifted;
/// The songs stay where they are, as an image; the copy is returned.
pub async fn copy(guard: &QueueGuard, owner: UserId, locked: bool) -> Lifted;
pub async fn end_image(guard: &QueueGuard, owner: UserId) -> usize;
pub struct PutDown { pub ready: usize, pub loading: Vec<(Reservation, QueryType)> }
pub async fn put_down(guard: &QueueGuard, owner: UserId, label: &str, songs: &[SavedSong]) -> PutDown;
```
**Decisions:**
- Lifted: entries whose `requester` is `owner` and whose standing is `Own`, in play order, never the one that is playing. A pending front is not playing and is lifted. A ready entry becomes `SavedSong::from_playing` of its metadata, with its `PlayLink::Url`/`Lavalink` link when the metadata has none; a pending one `of_asked`. One that gives no song stays and counts in `stayed`.
- A lifted place's reservation finds it gone and fills nothing (`Filled::Gone`), as after `/remove`.
- `copy` marks the same entries `Image { locked }`. A pending one stays pending and resolves in place. `copy` of someone who already has an image there adds to it, and the lock of the newer call holds for all of it.
- `end_image` removes every waiting `Image` entry of `owner`.
- `put_down` is one new block at the back, labelled `label`, in order. Songs whose `query()` is `NewYoutubeDl` or a `VideoLink` go in ready where the link and title are known; the rest are places held with `asked`, returned with their queries for the caller to look up. Nothing is looked up here.
- Locked: `ops::remove_on` (index, range containing one, id) and `ops::move_on` refuse with `OpRefused::Locked`, worded "That's **{owner}**'s queue, and it's locked here." without a name when unknown; `shuffle_upcoming` leaves locked entries at their places and shuffles around them. Skipping is unchanged.
- Audit: `Lift { owner, tracks }`, `Image { owner, tracks, locked }`, `EndImage { owner, tracks }`, `PutDown { owner, tracks }`, with a line each in `audit_view` and `/auditlog`'s choices.

- [ ] Tests first, on the fake player: each decision above, in both play modes; the current song keeps playing through all four; `turns` stay right (the next person's turn comes); a lifted owner's block is forgotten; the five Review Focus rows that concern a server. Sabotage: lift by block owner in place of requester; lift `Bought`. Commit.

### Task 3: The shelf

**Files:** Create `music/shelf.rs`, `db/person_queue.rs`, migration `20261230120000_person_queue.sql`.

```sql
CREATE TABLE person_queue (
    id UUID PRIMARY KEY,
    owner_id BIGINT NOT NULL,
    place INTEGER NOT NULL,          -- 0 is the slot
    name TEXT,
    songs JSONB NOT NULL,            -- Vec<SavedSong>, next to play first
    guild_id BIGINT,                 -- the server it was active in, else NULL
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (owner_id, place) DEFERRABLE INITIALLY DEFERRED
);
```
**Produces:**
```rust
pub enum Whereabouts { Active(GuildId), Parked(Vec<SavedSong>) }
pub struct PersonQueue { pub id: Uuid, pub name: Option<String>, pub at: Whereabouts }
pub struct Shelf { /* owner, queues (front = slot), limit */ }
impl Shelf {
    pub fn slot(&self) -> Option<&PersonQueue>;
    pub fn queues(&self) -> impl Iterator<Item = &PersonQueue>;
    pub fn create(&mut self, name: Option<String>) -> Created;          // new id, and what fell off
    pub fn rename(&mut self, id: Uuid, name: Option<String>) -> bool;
    pub fn destroy(&mut self, id: Uuid) -> Option<PersonQueue>;
    pub fn switch(&mut self, id: Uuid) -> Result<(), SlotBusy>;
    pub fn add(&mut self, id: Uuid, songs: Vec<SavedSong>) -> Result<(), NotParked>;
    pub fn remove(&mut self, id: Uuid, at: usize, song: &SavedSong) -> Result<bool, NotParked>;
    pub fn park(&mut self, songs: Vec<SavedSong>) -> Result<(), NothingActive>;
    pub fn take(&mut self, guild: GuildId) -> Result<Vec<SavedSong>, NothingParked>;
}
#[async_trait] pub trait ShelfStore: Send + Sync { load(owner) -> Vec<StoredQueue>; save(&Shelf); }
pub struct Slots { .. }                    // in MusicData; clones share
impl Slots { pub async fn open(&self, user: UserId) -> Result<SlotGuard, CrackedError>; pub fn available(&self) -> bool; }
pub struct SlotGuard { .. }                // derefs to Shelf; one per user at a time
impl SlotGuard { pub async fn commit(&mut self) -> Result<(), CrackedError>; }
```
**Decisions:** `create` puts the new queue in front; with an active slot it goes second, so an active queue is never displaced. Over the limit the last parked queue falls off and is returned. `switch` with an active slot is `SlotBusy`. Parking an empty list drops the queue, and the next one becomes the slot. A stored row with a `guild_id` loads as parked, with its songs. A save replaces the owner's rows in one transaction. No database: `available()` is false and `open` is `NoDatabasePool`. Dropping a `SlotGuard` uncommitted forgets the changes.

- [ ] Tests first: each decision; limits 1, 2 and 5; the store against Postgres (round trip, order, two owners, replace); two `open`s of one user wait, of two users don't. Commit.

### Task 4: Moves

**Files:** Create `music/moves.rs`.

```rust
pub struct Moved { pub songs: usize, pub stayed: usize }
/// `image`: leave one, locked or not.
pub async fn save(data: &MusicData, slot: &mut SlotGuard, actor: Actor, image: Option<bool>) -> Result<Moved, CrackedError>;
pub async fn load(data: &MusicData, slot: &mut SlotGuard, actor: Actor, guild: GuildId) -> Result<PutDown, CrackedError>;
pub async fn move_to(data: &MusicData, slot: &mut SlotGuard, actor: Actor, guild: GuildId, image: Option<bool>) -> Result<PutDown, CrackedError>;
pub async fn reclaim(data: &MusicData, owner: UserId, actor: Actor, guild: GuildId) -> Result<usize, CrackedError>;
```
**Decisions:** each takes a guild's lease only for its own list change, and commits the shelf after. `save` that cannot commit puts the songs back down and returns the error; `load` that cannot commit lifts them again. `load` ends the owner's image in that guild first. A game there refuses with `GameInProgress` and changes nothing.

- [ ] Tests first: each move; a store that fails on demand; a game. Then `random_runs_keep_the_rules`: 300 seeded runs of 60 steps, 3 people, 3 servers, both play modes, over every operation plus play, skip, finish, remove, move and shuffle, with a plain model beside them. After each step: the design's *Always true* 1, 2, 4 and 5; every song is accounted for (waiting, playing, played, parked, removed, fallen off or an image copy). A failure prints its seed and steps. Sabotage: skip the put-back; copy without marking. Commit.

### Task 5: The gate

**Files:** Create `music/turn.rs`; modify `music/ops/{reserve,add}.rs`, `music/queue.rs`, and in crack-core `music/queue_logged.rs`, `handlers/track_end.rs`, `commands/music/gp/playback.rs`, `music/resume.rs`, `commands/economy/shop.rs`, `commands/music/doplay.rs`.

```rust
/// The right to add songs to a server, as someone. Fields private.
pub struct Turn { owner: Requester, standing: Standing }
impl Turn { pub fn owner(&self) -> Requester; pub fn standing(&self) -> Standing;
    pub fn bought(by: UserId) -> Self;      // paid for in the shop
    pub fn house() -> Self;                 // autoplay and games
    pub fn resumed(owner: Requester, standing: Standing) -> Self; }
impl Slots { /** The door for people. */ pub async fn enter(&self, user: UserId, guard: &QueueGuard) -> Result<Turn, CrackedError>; }
```
**Decisions:** every function of `music::queue` and `music::ops` that adds entries takes a `&Turn`, and gives its owner to the block and its standing to the entries: `reserve`, `reserve_many`, `enqueue_resolved_tracks_back`, `_into` (and `ListLoad`), `enqueue_resolved_track_next`, `enqueue_track_back`, `enqueue_playing_back`, `enqueue_saved_runs`, `put_down`. `enter` only hands out the turn in this step and says so. The shop marks its play through `PlayTrace` (`bought: bool`), which already reaches every reserve.

- [ ] Tests first: a paid play is `Bought` and its neighbours are not; `/play`, `/playlist play`, `/aa saved` and the dashboard are `Own`; autoplay and games `House`; a compile-fail doc test that a `Turn` cannot be built by hand. Full workspace tests, clippy, fmt. CHANGELOG under Unreleased: nothing, as nothing changes for users. Commit.
