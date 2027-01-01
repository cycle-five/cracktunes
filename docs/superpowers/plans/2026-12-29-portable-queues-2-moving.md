# Portable queues, step 2: moving

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A person's queue follows them: an empty `/play` brings it to the server they are in, it is saved two minutes after they leave, and no command, restart or crash loses it.

**Architecture:** One door (`music/door.rs`) holds the person's shelf, then the server's lease, runs the moves the policy asks for, and lets songs be added. The policy (`music/policy.rs`) is a pure table. One keeper task, every 10 seconds, times people who left, retires used-up queues and writes shelves. A room that empties hands each person's songs to their shelf first.

**Tech Stack:** Rust, poise/serenity, sqlx, tokio; the operations of step 1.

**Spec:** docs/superpowers/specs/2026-12-29-portable-queues-design.md

## Global Constraints

- Lock order: a person's shelf, then one server's lease; never two leases; neither across a lookup, a Discord call or a first database load of somebody else.
- The bot's memory is the truth. Nothing waits for the database to finish a move.
- Rules (2 minutes, limit, sticky, add or overwrite) are values and functions in `policy.rs` only.
- "Songs" below means entries with `Standing::Own` whose requester is that person. Bought, house and image entries are never theirs to move.
- Without a database (`Slots::available()` false) everything behaves as v0.65.0.
- Replies in a channel never name another server, nor a queue's name or songs that are not in this server. What is private goes in an ephemeral reply.
- Music never starts in a room because someone joined voice.
- Messages live in `crack-common/src/messages.rs`, plain and short; names go through `escape`.
- A queue is lost only when used up, destroyed by its owner, or pushed off the end of a full list, and then its owner is told.

## Review Focus

- `/play x` in server B while the slot is active in A: the queue moves, then x is at its end; A's current song finishes there.
- The bot is kicked while someone's `/play` in the same server is resolving: the song and the queue end up in one place.
- Two `/play`s by one person at the same moment, in two servers: one queue, all songs, no deadlock.
- Restart with a queue playing: songs are in the room once, and nowhere parked as well.
- A person who played from outside voice is never timed out.

---

### Task 1: What the shelf has to know

**Files:** `crack-music/src/music/shelf.rs`, `crack-music/src/db/person_queue.rs`, tests beside them.

**Interfaces, produces:**
- `Whereabouts::Parked { songs: Vec<SavedSong>, was_in: Option<GuildId> }`. `was_in` is set only by `from_stored` for a row that was active when the last process ended; every other change to the queue clears it.
- `Shelf::seen(&mut self, songs: Vec<SavedSong>) -> bool`: refresh the active queue's last known songs; true when they changed.
- `Shelf::reactivate(&mut self, id: Uuid, guild: GuildId) -> bool`: the queue `id`, parked with `was_in == Some(guild)`, comes to the front and is active there. False otherwise, or when another queue is active.
- `Slots::active(&self) -> Vec<(UserId, GuildId, Uuid)>`: everybody whose shelf in memory has an active slot. Skips a shelf that is held.
- `Slots::peek(&self, UserId) -> Option<Shelf>`: a copy of the shelf in memory; never loads, `None` when held or not in memory.

- [ ] Tests: a row active in G loads as `Parked { was_in: Some(G) }`; `add`, `take`, `switch` away and back clear it; `reactivate` takes the right id only, refuses a wrong guild and a busy slot; `seen` with the same songs says false; `active` lists two people in two servers and skips a held one.
- [ ] Implement, run, commit `feat: a shelf knows where a queue was`.

### Task 2: The policy

**Files:** create `crack-music/src/music/policy.rs`; no queue, no Discord, no clock in it.

**Interfaces, produces:**
```rust
pub enum SlotAt { Empty, Parked, Here, Elsewhere }
pub enum OnAdd { AddHere, StartNew, MoveThenAdd }
pub enum OnBring { ResumeHere, LoadHere, MoveHere, Nothing }
pub enum Sticky { Off, Always }
pub enum Emptied { ByMember(UserId), ByItself }   // /clear /stop /leave; kick, idle, a game starting
pub enum Fate { Park, Destroy }
pub struct Rules { pub away_after: Duration, pub limit: usize, pub sticky: Sticky }
pub fn on_add(slot: SlotAt) -> OnAdd;
pub fn on_bring(slot: SlotAt) -> OnBring;
pub fn image(rules: &Rules) -> Option<bool>;        // Off: None. Always: Some(false)
pub fn has_left(rules: &Rules, away: Option<Duration>) -> bool;
pub fn on_emptied(how: Emptied, owner: UserId) -> Fate;
```
`Rules::default()`: 120 s, `QUEUE_LIMIT`, `Sticky::Always`. `Rules` is part of `MusicData`, set once from the bot's config: a new setting `queue_sticky` (`off` or `always`, env `QUEUE_STICKY`), read the way `playlist_limit` is. An unknown value logs a warning and means `always`.

A game starting is `ByItself`: everyone's queue is parked, the host's too.

- [ ] Tests: one table test per function, every row of the design's *Playing*, *Leaving*, *Clearing* tables; the setting's three cases.
- [ ] Commit `feat: the rules for people's queues, in one table`.

### Task 3: One door for adding and bringing

**Files:** create `crack-music/src/music/door.rs`; modify `turn.rs`, `shelf.rs` (`enter` goes), `ops/add.rs`, `crack-core/src/music/queue_logged.rs`, `crack-core/src/commands/music/doplay.rs`; tests in `door/tests.rs` and the random run.

**Interfaces, produces:**
```rust
/// Hold `user`'s shelf, make the slot active in `guild` as the policy says,
/// then run `add` under the server's lease.
pub async fn adding<T>(
    data: &MusicData, user: UserId, guild: GuildId, actor: Actor,
    add: impl AsyncFnOnce(&QueueGuard, &Turn) -> Result<T, CrackedError>,
) -> Result<Entered<T>, CrackedError>;
/// An empty `/play`.
pub async fn bring(data: &MusicData, user: UserId, guild: GuildId, actor: Actor)
    -> Result<Brought, CrackedError>;
pub struct Entered<T> { pub value: T, pub brought: usize, pub stayed: usize, pub fell_off: Vec<PersonQueue> }
pub enum Brought { Songs { count: usize, stayed: usize }, AlreadyHere, Nothing }
/// Make the slot agree with the server's list: refresh the last known songs,
/// or retire the queue when none of its songs waits or plays there.
pub(crate) fn settle(data: &MusicData, slot: &mut SlotGuard);
```

Decisions:
- Order inside `adding`: open the shelf; `settle`; refuse a game in `guild` or a bot that is not connected there, before anything changes; move if the policy says so; take the lease; `start` the queue when there is no active one; run `add`; `keep`; let the lease go, then the shelf, then write. `add` holds places only and never looks anything up.
- When `add` fails, the shelf is as it was before `start` (a queue that fell off is back). A move that had already happened stays.
- A person's `Turn` is neither `Clone` nor `Copy` and lives only inside `add`. `Turn::bought`, `house` and `resumed` stay as they are, and bought songs do not pass the door.
- Without a database, `adding` runs `add` under the lease with an own turn, and `bring` is `Nothing`.
- With a person's turn (`own`, `bought`) every entry's requester is the turn's owner, when it is added and when its place is filled, whatever the track says, so its owner can always lift it. `Turn::resumed` and `house` keep the requester each entry has: a song moved into someone else's block is still its requester's after a restart.
- `Slots::enter` is deleted. `reserve_track`, `load_list`, `queue_resolved_list` and `ops::add` reserve inside `adding`; their lookups run after it returns.
- Places still loading that a move put down are looked up by one background task per move, through the bot-wide resolver as `Kind::Fill`, with the same settling as a list load but no reply: `door::look_up(data, loading)`. `/stop` and `/leave` end them as they do any lookup.
- A move runs in its own spawned task that `adding` and `bring` await, so a dropped command cannot cut it.
- `settle` retires a queue only when none of its songs waits, loads or plays. A song counts by its requester, not by its block.
- A place lifted while `/play` was looking it up is not "removed": `/play` answers `PLAY_MOVED_WHILE_LOADING` ("That song moved with your queue."). Lookups learn it from the reservation (`Filled::Gone` when the entry was lifted is told apart from a removal).
- Notes on `/play`'s reply: `brought > 0` adds "Brought your N songs along."; `fell_off` queues with songs are told to the person alone.

- [ ] Tests, each with fake players and the memory store: every row of `on_add` and `on_bring` end to end; the Review Focus lines 1 to 3; `add` failing after a queue fell off; a game in the target; no database; the last song of a queue playing, then `/play`; a loading place that moves is filled in the new server; a turn that outlives `add` does not compile.
- [ ] The random run of step 1 drives the door too: `adding`, `bring`, and the same checks after every step, plus *Always true* 1: every own song is in the server where its owner's slot is active.
- [ ] Commit `feat: songs are added through the owner's slot`.

### Task 4: Leaving

**Files:** create `crack-music/src/music/keeper.rs`; start it in `crack-core/src/config.rs` beside the metrics sampler; delete nothing.

**Interfaces, produces:**
```rust
pub trait Listeners: Send + Sync { /// Who is in the bot's channel; `None`: the bot is in none, or unknown.
    fn of(&self, guild: GuildId) -> Option<HashSet<UserId>>; }
pub struct Keeper { /* MusicData, Arc<dyn Listeners>, away: HashMap<(UserId, Uuid), Presence> */ }
impl Keeper { pub async fn tick(&mut self, now: Instant); pub async fn run(self); }
```

Decisions:
- `run` ticks every 10 s. A tick goes through `Slots::active()`: open the shelf (skip one that is held), `settle`, then compare with `Listeners`.
- `Presence` is `NeverSeen`, `Here` or `AwaySince(Instant)`. Only someone seen in the channel can be away. A queue brought back by a restart starts as `AwaySince(now)` when its owner is not there.
- Away for `rules.away_after`: `moves::save` with `policy::image`. A game in the server, or `Listeners` answering `None`, changes nothing and keeps the time.
- `settle` refreshes the last known songs, so a write follows a change; shelves are written at most every 30 s per person by the keeper, and `Slots::flush` runs on every tick for those that failed.
- One person's error is logged and the tick goes on. A tick never overlaps another.
- Nothing is posted when a queue is saved.

- [ ] Tests with paused time: gone 110 s and back changes nothing; gone 120 s parks, with `Off` lifting the songs and `Always` leaving a loose image that plays on; the playing song is not cut; never seen is never timed; the bot moving to another channel starts the time for those left behind; a held shelf is skipped and done on the next tick; a store that fails is written later; a queue whose last song ended is retired and the next one takes the slot, silent.
- [ ] Commit `feat: a queue is saved two minutes after its owner leaves`.

### Task 5: Emptying a room

**Files:** `crack-music/src/music/voice/leave.rs`, `ops/edit.rs` (`clear`), `ops/end.rs` (`stop`, `leave`), `guild_queue.rs` (`Queues::discard`), `crack-core/src/commands/music/gp/commands.rs:640-655` and the other `/gp` and walk-on callers of `stop_queue`/`disconnect` that can meet a non-empty queue.

**Interfaces, produces:**
- `door::empty(data, guild, how: Emptied, actor) -> Saved { people: usize }`: for each person with songs there, one shelf at a time, then the lease: `settle`, lift, then park or destroy as `on_emptied` says. Called before `/clear`, `/stop` and `/gp start` do what they do today; what they then remove leaves alone own songs that arrived after `empty` was done.
- `Queues::discard(guild)` moves the list to `leaving` in one step, instead of dropping it. `settle` looks for an active queue's songs in `leaving` too, and parks them from there. `disconnect` never takes a lease: it discards, parks each person from the detached list, then drops it.

Decisions:
- `/gp start` owns playback before it stops the queue (its comment says why), so `empty` takes the lease as whoever owns playback, and the refusal "a game is on" is not its business. Music and a game never share a list, so this is the only moment the two meet.
- `/leave` and `disconnect` must work during a game and while a lease is held (existing tests keep their assertions).
- `disconnect` waits for memory only. Shelves are written by the keeper; someone else's shelf that is held is parked by whoever holds it, through `settle`, before the detached list goes.
- Uploads, bought songs, autoplay's picks and loose images end with the room, as today.
- `/clear` keeps the song that is playing. Replies gain, when `people > 0`: "Saved N people's queues for later." The person who cleared is not counted.
- Audit rows stay as they are, plus the `Lift` rows the moves write.

- [ ] Tests: `/clear`, `/stop`, `/leave` by one of three people with songs; a kick; idle; `/gp start`; a kick while another command holds the lease, and while a person's shelf is held; Review Focus line 2; a song added right after `/clear` stays; without a database, exactly today's behaviour.
- [ ] The random run gains clear, stop, leave and kick.
- [ ] Commit `feat: an emptied room saves everyone's queue`.

### Task 6: Restart and crash

**Files:** `crack-core/src/music/resume.rs`, `crack-music/src/db/queue_snapshot.rs`, `crack-core/src/config.rs` (shutdown).

Decisions:
- `SnapshotTrack` gains `queue: Option<Uuid>` (`#[serde(default)]`): the id of the person's queue, for own songs, taken from the shelves when the snapshot is. 🪤 `Slots::peek` answers `None` for a shelf that is held (a write may hold it for seconds) as well as for one that is not there: the two must not be confused, or a restart starts a second queue with the same songs. The id has to be readable while a write runs; an own song whose queue is not known is marked so in the row, and is not taken for a row of v0.65.0.
- Shutdown: `settle` every active shelf and `flush`, before the snapshots, on a 1 s budget of its own; then the snapshots with their 3 s as today, whatever became of the flush. `flush` writes several shelves at once (at most 8), so one slow write doesn't hold up the others.
- Resuming a room (`ResumePlan::Resume`), before the songs go back, for each owner of own songs: open the shelf and
  - with a queue id: `reactivate`. When that is refused, the owner has already taken it elsewhere, so their songs are left out (a queue that is already active here again takes its songs);
  - marked as not known: left out as well, since the shelf has them;
  - without one (written by v0.65.0): `start` a queue there; when the slot is busy, or the shelf can't be opened, the songs go back as a loose image.
- The song that was playing goes back whoever's it is.
- Not resuming a room needs nothing: the shelves load as parked.
- A crash writes no snapshot: the shelves load as parked with their last known songs.

- [ ] Tests: a round trip with three owners; not resumed; resumed after one owner loaded theirs elsewhere; a snapshot of v0.65.0 (the JSON literal); a crash (new `Slots`, no snapshot); no song in two places after any of them.
- [ ] Commit `feat: a restart brings queues back once`.

### Task 7: What people use

**Files:** `crack-core/src/commands/music/doplay.rs`, create `crack-core/src/commands/music/myqueue.rs` (tests beside it), the command list, `GP_BLOCKED_COMMANDS`, README, CHANGELOG, `Cargo.toml` version 0.66.0.

Decisions:
- `/play` takes an optional query. Without one: `door::bring`, after joining the author's channel as any `/play` does. `Songs`: "Brought your N songs here." (and how many uploads stayed). `AlreadyHere`: `/resume`'s behaviour when paused, else "Your queue is already playing here.". `Nothing`: `PLAY_NOTHING_SAVED`: "There's nothing to play. Try `/play` with a song." A blank query counts as none. `/playnext` keeps its required query.
- `/myqueue`, slash only, every reply ephemeral, all through the shelf and the door:
  - `show`: each queue: name or "Your queue", where ("playing in this server", "playing in another server", "saved"), how many songs, the first ten.
  - `new [name]`: a new queue in front; refused while the slot is active, with words that say to save first.
  - `save`: `moves::save` with `policy::image`.
  - `here`: as an empty `/play`.
  - `switch <queue>`: parks an active one first, then brings the chosen one to the front, saved. Autocomplete by name and size.
  - `rename <name>`, on the slot's queue; the name rules of a playlist (`ListName`).
  - `remove <number>`: one song of the slot's queue, numbered as `show` numbers them; the reply names it.
  - `clear`: destroys the slot's queue, its waiting songs in a server included; asks nothing, says how many went.
- `here` is refused during a game with the game's usual words; the rest works anywhere, with `save`, `switch`, `remove` and `clear` refused only when the queue is active in a server with a game.
- README: one row per command and a short "Your queue follows you" section. CHANGELOG 0.66.0: Added and Changed (`/clear`, `/stop` and `/leave` save other people's queues; leaving voice for two minutes saves yours).

- [ ] Tests: the replies as pure functions of `Brought`, `Shelf` and `Moved`; every reply of `/myqueue` ephemeral, pinned as `/playlist`'s are; the registry test shows `/play`'s option as not required.
- [ ] Commit `feat: /play alone brings your queue, and /myqueue` and `chore: v0.66.0`.
