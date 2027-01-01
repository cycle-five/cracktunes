# Portable queues, step 2b: the current song comes along

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** When a person's queue leaves a server, the song playing there goes with it if it is their own, and picks up where it was.

**Architecture:** The queue keeps a clock for its current entry, so its position is known at once, without asking the player. A saved song and a queue entry can carry a place to start from; the players start there. Lifting, saving and restoring then treat the playing song as the first of the queue.

**Tech Stack:** Rust, songbird (our fork keeps a seek asked for while a track loads), Lavalink; the operations and door of steps 1 and 2.

**Spec:** docs/superpowers/specs/2026-12-29-portable-queues-design.md, *The song that is playing*

## Global Constraints

- As in step 2's plan: lock order, memory is the truth, nothing waits for the database, private replies, plain words.
- Reading the position never waits: no question to a player in a lift, a save, `settle`, `disconnect` or the keeper.
- One function decides where a song picks up: `resume_point(position, duration) -> PickUp`, with `FromTheTop` (under 5 s in, or no duration known: a live stream), `At(position - 3 s)`, or `Over` (less than 10 s left). The restart uses it too, in place of its own constants.
- A song that can't be started at its place plays from the top; it is never lost and never skipped for that.
- Old rows (`person_queue`, `queue_snapshot`) read as before, and v0.65.0 can read what this writes.

## Review Focus

- A song paused for an hour, then moved: the place is where it was paused.
- `/seek` just before the move, and a song on repeat.
- The prepared next song when the current one is taken away.
- The bot is kicked while the song plays.
- Moving back and forth quickly: each move may lose at most the 3 seconds, never the song.

---

### Task 1: A clock, and a place to start

**Files:** `crack-music/src/music/guild_queue.rs`, `player.rs`, `songbird_player.rs`, `lavalink/{player,router}.rs`, `view.rs`, `crack-music/src/saved_song.rs`; create `crack-music/src/music/pick_up.rs`.

**Interfaces, produces:**
- `pick_up::{PickUp, resume_point}` as above.
- `State` keeps `clock: Clock` for the current entry: starts at its `Playable`, stops while paused and for good when the list is frozen, is set by a seek that succeeded, starts at the entry's start place, wraps at the duration on repeat. `GuildQueue::position(&self) -> Option<(Uuid, Duration)>`, without waiting.
- `QueueEntry.start_at: Option<Duration>` and `PlayRequest.start_at: Option<Duration>`. Songbird: play, then seek before it is heard. Lavalink: the position of the first update. The router hands it to whichever plays, also when one takes over from the other.
- An entry with `start_at` that ends as failed before it was playable, or whose seek failed, is played once more from the top, as the same entry; listeners hear of one song.
- `SavedSong.at: Option<Duration>` (serde default). `put_down` turns it into the entry's `start_at`; a loading place keeps it until it is filled.

- [ ] Tests: `resume_point`'s table; the clock through playable, pause, resume, seek, repeat, freeze (paused time); a ready entry and a filled place that start at their place, first or after waiting their turn, prepared or not; a failed seek plays from the top once, and a second failure ends the song as today; the router's hand-over; a stored song with and without `at`.
- [ ] Commit `feat: a queued song can start where it was`.

### Task 2: The current song goes along

**Files:** `guild_queue/lift.rs`, `queue.rs`, `door.rs`, `moves.rs`, `mine.rs`, `keeper.rs` (tests), `homecoming.rs`, `crack-core/src/music/resume.rs`, `crack-core/src/commands/music/myqueue.rs`, `crack-music/src/db/queue_snapshot.rs`, `CHANGELOG.md`, `README.md`, the random run.

Decisions:
- `lift`, `take_left` and `own_songs` begin with the playing song when it is the owner's own, has a lasting link and isn't `Over`, with `at` from the clock and `resume_point`. `lift` stops it as a skip does for the room: the next song starts, autoplay and the messages behave as after a skip, but no `Skip` row is written: it is in the `Lift` row.
- `copy` puts it in the copied songs and marks the one that plays on as the image.
- What becomes of the owner's playing song is the caller's to say, from the policy: `Playing::Comes` (a move, `/myqueue save` and `switch`), `Playing::Saved` (`/stop`, `/leave`, a kick, idling out, a starting game: the room ends) or `Playing::Finishes` (the keeper's 2 minutes, and `/clear`).
- `Finishes`: only the waiting songs are parked. The song plays on in the room as it is (as the image, where a copy stays), and the parked queue remembers it: `Whereabouts::Parked { finishing: Option<(GuildId, Uuid)>, .. }`, the server and the entry, in memory only. A queue with nothing waiting is parked empty for as long as that song plays, and is used up when it ends: the keeper's tick and `settle` see to it.
- Taking such a queue somewhere (`take` through the door: an empty `/play`, `/myqueue here`) first fetches that song if it is still playing: under that server's lease, let go before the target's is taken, it is lifted (or copied, where it is an image) with its position, and comes first. Ended meanwhile: it was played, and the rest comes. When the queue is brought back to the very room where it plays, it is not fetched: it stays the current song, `Own` again, and the rest goes in behind it.
- `finishing` is forgotten when a new queue starts in front, when the queue is changed by `switch`, `clear` or a restart, or when the song has ended. After a restart the song goes back into its room as the snapshot has it, and is not fetched.
- A load into a room where the owner's image is playing the song the queue starts with (same link): that entry becomes `Own` again and plays on, and the song isn't put down. A waiting image ends as before.
- A queue is used up when nothing of it waits, loads or plays, as now. A queue whose only song is playing now moves with one song.
- Restart: a playing row of someone's own follows their queue like their other rows; the special case that always put it back goes, with the row's `playing` note if nothing else needs it. A waiting song's `start_at` is kept in its row.
- A restart with seconds left of a song (`Over`) picks it up where it was, as before, and doesn't play it whole again.
- `/myqueue show`: the playing song first, as "▶ title", without a number; the numbers count the waiting ones, as `remove` does. `clear` lets it play on, as now.
- Two leftovers: `/myqueue clear` doesn't count a copy's songs on top of the queue they copy; an empty `/play` resumes a paused room also when every song stayed behind.
- CHANGELOG: the 0.66.0 entry says the song that's playing comes along and picks up where it was. README likewise.

- [ ] Tests: each way out of a room (move, save, `/stop`, `/leave`, kick, game); the 2 minutes and `/clear`, each followed by: the song ends; the owner takes the queue to another server before it ends, and after; the owner comes back and brings it to the same room, before and after; with a copy left and without; the next song starts, in linear and round robin; nothing next; somebody else's, bought and uploaded playing songs stay; the image cases; the restart cases of `restart_tests.rs` with the playing song; Review Focus lines.
- [ ] The random run's model: the playing song goes along with a position that never goes backwards by more than 3 s per move, and is never lost or doubled.
- [ ] Commit `feat: the song that's playing comes along`.
