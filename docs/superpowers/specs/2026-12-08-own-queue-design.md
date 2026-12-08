# The queue is ours — design

Date: 2026-12-08. Project 1 of 2 toward cracktunes#398 (Lavalink as a second
player). This project changes who owns the queue and nothing a user can see.
Project 2 (Lavalink behind the same seam, chosen per track) gets its own spec
once this one has shipped.

## Intent

Age-gated YouTube plays only through Lavalink with a signed-in account (spike,
2026-12-07). The owner's direction: "Lavalink works", and (2026-12-08) "let's
do everything in our own queue and just route to songbird and lavalink."

Today that is not possible, because songbird owns the queue:

- The list of tracks is songbird's `TrackQueue`. It advances itself and
  preloads the next track itself.
- Who asked for a track and what it is called live on the songbird
  `TrackHandle` (`TrackData`).
- Track endings arrive as songbird `EventContext`s, on songbird's event task.
- The queue seam (`music::ops` over the primitives in `music::queue`, sealed by
  `clippy.toml`) seals *changes*. It takes `&Call` and returns `TrackHandle`,
  and many files outside it *read* songbird directly: `current_queue()`
  appears 40 times in 13 files (tests included), and songbird's track and event
  types are named in about 20 files, plus `get_info()` and `uuid()` reads.

A Lavalink track has no `TrackHandle`, so every one of those sites would need a
second code path. The owner called this "an opportunity to enforce a seam and
ownership": finish the seam so that it speaks our types in both directions, and
make songbird one player behind it.

## Goals

1. One queue per guild, owned by crack-music, holding every track with its
   requester and metadata as plain data.
2. A small player interface underneath. The queue decides what plays; a player
   plays one track and reports what happened.
3. Every read of the queue, and every track event, reaches the rest of the
   workspace as our own plain types.
4. The finish line is a lint (owner-approved 2026-12-08): no songbird queue or
   track type outside the one module that drives songbird.
5. No behaviour change. The existing tests are the net: their assertions stay,
   only their setup changes.

## Non-goals

- Lavalink, `lavalink-rs`, routing, or any change to voice connection
  ownership. That is project 2.
- The TTS audio relay (owner, 2026-12-07: out of scope).
- Removing songbird's *input* types (`Input`, `YoutubeDl`, `AuxMetadata`) from
  resolution and metadata code. They describe sources, not the queue.
  `AuxMetadata` in particular is used across the workspace and the database
  layer; replacing it is a separate job.
- Voice joining (`Call`, `Songbird`, `join_permitted`, `connected_call`). Those
  bans stay as they are.
- Production deploy. This ships to TuneTitan.

## Anti-goals

These would make the work a failure even if it compiled and passed:

- **Two owners.** Any design where songbird's `TrackQueue` still holds more
  than our queue told it to, or where order is decided in two places.
- **A wrapper that leaks.** A `QueueEntry` that carries a `TrackHandle`, or a
  read type with a songbird type in a public field. The lint must be met by
  design, not by `#[expect]`.
- **A visible change.** A longer gap between songs, a different reply, a
  different audit row, a queue that resumes differently after a restart.

## Approaches considered

**A. Our queue is the only queue; a player holds one track. (Chosen by the
owner, 2026-12-08.)** Songbird's built-in queue is not used. The queue hands
the player one track to play and, as a hint, one to prepare. The player reports
started / ended / failed. Lavalink has this exact shape (one track per player,
the same events), so project 2 is a second implementation of the interface. The
cost: we take over what `TrackQueue` did for free (advancing, preloading,
moving on after a failure) and must prove the preload behaves the same.

**B. Our queue is the truth; songbird's queue kept as a two-deep buffer.**
Cheaper at first, since songbird still advances and preloads. Rejected: two
queues to keep in agreement on every reorder, remove and shuffle that touches
"next", and Lavalink does not fit it.

**C. Keep songbird's queue and wrap it in our types.** Least work, and it would
satisfy the lint. Rejected: songbird stays the owner, so Lavalink would need a
separate queue of its own, which the owner ruled out.

## Design

### The pieces

```
commands, dashboard, buttons, handlers        (crack-core, crack-web, crack-gp)
        │  ops (changes)        │ views (reads)        ▲ queue events
        ▼                       ▼                      │
   music::ops  ──────────►  the guild's queue  ────────┘      (crack-music)
                                 │  play / prepare / pause / seek …
                                 ▼            ▲ player events
                            Player (trait)
                                 │
                         SongbirdPlayer  ── the ONE module that names
                                            songbird's track and queue types
```

### A queued track

A queue entry is plain data:

- **id** — our own `Uuid`, minted when the entry is created. It replaces
  `TrackHandle::uuid()` everywhere an id is used today: the dashboard's
  move-by-id, the audit log's `TrackRef`, `/gp`'s round tracking, the walk-on
  theme marker, the status card.
- **what to play** — plain data sufficient to start it: at minimum a link
  (http/https URL), with the variants today's sources need (a Discord
  attachment URL, a search phrase if any path still plays a search directly).
  The builder audits `NewQueryType::get_track_source_and_metadata`,
  `build_track` and the callers of `enqueue_input_back` (which take an
  arbitrary songbird `Input` today) to fix the variant list. Tests that queue
  a local file use the fake player, or a test-only variant. The queue resume path already rebuilds
  every track from a URL alone, which shows this is enough for normal tracks.
- **metadata** — title, artist, URL, duration, thumbnail: what `/queue`,
  `/nowplaying`, the dashboard, autoplay's seed and the snapshot read today.
  It may stay an `AuxMetadata` (see non-goals).
- **requester** — `music::remote::Requester` (`Auto` or `User`). The "user id 1
  means autoplay" convention stops at the database and audit boundary.

The songbird `Input` is built from the entry **inside the songbird player**, at
the moment the track is played or prepared. That is where
`crack_types::ytdl_for_url`, the proxy fallback and `sources::retry` are
applied, so all three keep applying to every track. `QueuedTrack`, `new_track`
and `TrackData` move into the songbird player module or disappear; nothing
outside it can build a songbird `Track`.

### The queue

One per guild, held in `MusicData`, created lazily the first time the guild's
queue is asked for (a `Call` exists before a join succeeds, and tests build
queues on standalone calls) and dropped by `music::disconnect`. It holds:

- the current entry, if any
- the upcoming entries, in order
- paused and repeat flags
- the player

It is the only thing that decides what plays next. Its operations are the
existing primitives, with the same names and audit records, taking the
`QueueGuard` as now but no `&Call`: add to back, add next, add a batch, remove,
move, move by id, shuffle behind current, clear, drain after current, skip,
stop, pause, resume. `music::ops` keeps its role and its public outcomes;
`Done` and `Settle` carry a guild instead of an `Arc<Mutex<Call>>`.

**Advancing.** The queue runs one task per guild that reads the player's
events. When the current track ends or fails, it takes the next entry, tells
the player to play it, and publishes a queue event. An event for a track that
is no longer current is ignored: that one rule replaces today's "stop, dequeue,
then resume" sequence in `force_skip_top_track` and the notes about songbird
firing `End` late.

**One ended event per entry, from the queue.** Every entry that was current
gets exactly one "ended" event, published by the queue: when the player
reports its end or failure, or at the moment a skip, stop, clear or disconnect
removes it. The player's own late report for an entry the queue has already
ended is dropped by the rule above. Subscribers (`/gp`'s reveal, the track-end
listener's skip-vote, metrics and status work) therefore still hear about a
stopped track, as they do today through songbird's `End`.

**Skip** becomes: record the audit row, drop the current entry, publish its
ended event as skipped, tell the player to stop it, play the next.

**Repeat and pause across tracks**, as today:

- Repeat belongs to the current entry. It is cleared whenever the current entry
  changes (today it is a loop on that one track's handle). The songbird player
  implements it with songbird's own loop, so a repeated track restarts with no
  gap and no second resolve.
- A skip while paused starts the next track playing (today's
  `force_skip_top_track` resumes). Stop clears both flags.
- Autopause keeps its order: the listener pauses after the next entry has been
  started.

**Volume.** The queue gives the player the guild's volume with each entry it
plays. That replaces `ModifyQueueHandler` setting it after every `End`.

**Locks.** The `QueueGuard` lease keeps its meaning (playback exclusion between
users and `/gp`, and the audit actor). The advance task does not take the
lease, as songbird's own advance does not today. It takes the queue's internal
lock, and the songbird player takes the `Call` lock briefly to start a track.
The order is always queue lock, then `Call` lock; nothing waits for the queue
lock while holding the `Call`. Nothing slow (Discord HTTP, resolution, the
database) runs under either.

**The gap budget.** Songbird advances inside its own event task; ours adds a
channel hop and two short locks. A few tens of milliseconds is acceptable,
because the next track is already prepared. A test asserts that an end starts
the prepared track without resolving again; the by-ear check on TuneTitan is
the final word.

### The player interface

A trait in crack-music. One implementation ships in this project
(`SongbirdPlayer`) plus a scripted fake for tests.

Commands, all for the guild's one playing track:

- play this entry (optionally starting paused, or at a position, for resume)
- prepare this entry as the likely next one; forget the prepared entry
- pause, resume, stop
- seek, with a bounded result (done / failed / timed out)
- set volume, set repeat
- read position and play time, bounded by `TRACK_INFO_TIMEOUT`

Events, each naming the entry's id:

- **playable** — audio is actually ready (songbird's `Playable`, which `/gp`
  and walk-on themes wait for)
- **ended** — with play time and whether it finished or was stopped
- **failed** — with play time and the error text that `track_failed` reports

Paused and repeat are answered from the queue's own flags, not by asking the
driver. That removes the "a stalled driver never answers `get_info`" bound from
every flag read. Position still asks the player.

**Preload.** Today `enqueue` passes songbird an explicit preload time (duration
minus five seconds) so the next track's stream is opened before the current one
ends. The queue keeps that: whenever "next" is known or changes, it gives the
player the entry to prepare. The songbird player holds it as a paused track and
readies it at the same five-seconds-before-the-end mark `TrackQueue` used
(`make_playable`), then starts it when told to play that same id. If "next"
changes (shuffle, move, remove, play-next), the stale prepared track is
discarded. An entry with no known duration is not preloaded, as today. This is
the riskiest part of the project; see Testing.

**Walk-on themes** are mixed over the queue, which only songbird can do. They
stay a songbird-only function in the player module (`play_beside_queue` today),
outside the trait. A theme is not a queue entry: the caller subscribes to that
one id's events (playable, failed, ended), the same mechanism `/gp` uses, and
the queue's listener never hears about it, so `without_themes` is no longer
needed. Project 2 will have
to decide what a theme does when Lavalink holds the voice connection.

**`/gp`** keeps using the queue under its lease. Its per-track handlers become
a subscription to one entry's events (playable, ended, failed, with play time),
and its seek and stop go through the queue. No rule of the game changes.

### Reads

One read type replaces `Vec<TrackHandle>`: a snapshot of the guild's queue —
current entry, upcoming entries, paused, repeat, voice channel — taken under
the queue's lock and returned by value. `remote::TrackSummary` and
`remote::QueueState` are the model and may simply become views of it.

Everything that reads songbird today reads this instead: `/queue` and its
paging embed, `/nowplaying` and the status card, the `/play` reply and its
time-until-play estimate, `track_failed`, the idle handler, the metrics
sampler, `disconnect`, autoplay's seed, the shutdown snapshot in
`music::resume`, and the dashboard.

### Events to the rest of the bot

`TrackEndHandler` and `ModifyQueueHandler` in crack-core stop being songbird
`EventHandler`s. crack-music calls a listener (the same pattern as the existing
`Surface` trait, implemented in crack-core) with a plain value: which entry
ended, how (finished / skipped / failed with error), and what is current now.
The handler's logic is unchanged: metrics, forget skip votes, the `/gp` early
return, autopause, the failure notice, autoplay, the status message.

The listener runs on the queue's own task behind the existing panic guard
(`handlers::guarded`'s job), so a panicking handler still cannot stop a guild's
queue.

### Queue resume

`music::resume` writes its snapshot from the read type plus the player's
position, and restores by adding the entries and playing the first at its saved
position and paused state. Today's rule survives: a failed seek must not lose
the track, so it plays from the start instead.

### The lint

`clippy.toml` gains `disallowed-types` for songbird's queue and track types:
`songbird::tracks::{Track, TrackHandle, TrackQueue, TrackState, PlayMode,
LoopState}` and `songbird::events::TrackEvent`. The songbird player module
carries the one reasoned `#[expect]`.

`songbird::EventHandler` and `EventContext` are **not** banned: voice-wide
handlers that are not about tracks keep them (`handlers/idle.rs`'s periodic
tick, `admin/defend.rs`, `admin/random_mute_lol.rs`, and
`handlers::add_global_handler`). They cannot reach a track through them,
because `EventContext::Track` carries the banned types and registering for a
track event needs the banned `TrackEvent`. The idle handler reads our queue
instead of matching `EventContext::Track`. `handlers::add_track_handler` moves
into the player module. Existing `disallowed-methods`
entries for those types become unreachable outside that module and are trimmed
to what still guards something.

Test code is held to the same lint. Tests of queue behaviour run against the
fake player; only the songbird player's own tests touch songbird.

Any other `#[expect]` for this lint needs a reason the owner would accept, and
the plan lists each one.

### The dead queue in crack-testing

`crack-testing/src/queue.rs` (`CrackTrackQueue`) is unused by the bot, the
dashboard and crack-music. The owner's call (2026-12-08): salvage what is worth
keeping and delete it. What is worth keeping is its operation list (push front
and back, insert, remove, shuffle, append), which the new queue already covers.
Delete the file, the `q` field and `ensure_queue` (which leaks a `Box` per
guild), and the `CrackTrackClient` methods that exist only to feed it.

## Order of work

Two pull requests, each released and deployed to TuneTitan on its own, so a
regression can be pinned to one of them.

**Step 1 — reads and events through our types (v0.50.0).** Songbird still owns
the queue. Add the read type and the plain event, served from songbird inside
crack-music. Entry ids in this step are songbird's own track uuids; we mint
them from step 2. Move every reader and both handlers onto them. Change `ops`,
`Done` and `Settle` to stop exposing `Call` and `TrackHandle`. Delete
`CrackTrackQueue`. Turn the lint on with `#[expect]`s only inside crack-music's
queue, ops and track-data modules.

**Step 2 — the owner changes (v0.51.0).** Add the player trait, the songbird
player and the fake. Rewrite the queue primitives over our own list. Move
`/gp`, walk-on themes and resume onto entry ids and the event subscription.
Stop using `TrackQueue`. Shrink the lint's `#[expect]` to the songbird player
module.

Step 1 changes many files and no behaviour. Step 2 changes behaviour-critical
code in few files. That is the reason for the split.

## Testing

- **The existing tests are the specification of "no behaviour change".** The
  ops tests, the primitive audit tests, the resume tests, `/gp` playback tests
  and `track_failed` tests keep their assertions. Where a test asserted on a
  `TrackHandle` it asserts on the entry instead.
- **The fake player** scripts events (playable, ended, failed, late or
  duplicate events for a track that is no longer current) so the advance logic
  is tested without songbird's scheduler. New tests cover: advance on end,
  advance on failure, a stale event is ignored, skip during prepare, the
  prepared entry follows every reorder, repeat, stop, and that nothing slow
  runs under the queue lock.
- **The songbird player** has its own tests against a standalone call: it
  builds the input through `ytdl_for_url` and `retry`, attaches what it needs,
  prepares at the right mark and discards a stale prepared track.
- No test touches the live network (`crack-testing-hits-live-youtube`). Local
  runs go under the memory cap.
- **TuneTitan, after each step,** by ear and by eye: play a link and a search;
  the gap between two songs is no longer than on v0.49.0; skip, play-next,
  shuffle, move, remove, clear, pause, resume, seek, repeat, volume; a track
  that fails names itself; autoplay continues; a `/gp` round; a walk-on theme
  over music; the dashboard's queue, controls and add; restart the bot and the
  queue resumes at its position.

## Risks

- **Preload outside `TrackQueue`.** If a paused track cannot be readied the way
  `TrackQueue` does it, the fallback is a short gap, which the anti-goals
  forbid. Prove this first in step 2, before the rest is built on it.
- **Event ordering.** Songbird delivers `End` after `stop()` returns. The
  "ignore events for a track that is not current" rule must hold for skip,
  stop, clear and disconnect; each has a test.
- **Size.** About thirty files change in step 1. The lint is what proves none
  was missed.

## Left to the builder

- Names of types, modules and methods.
- Trait object or enum for the player; channel or callback for events.
- The lock type inside the queue and how the preload mark is scheduled.
- How the read type relates to `remote::TrackSummary` (reuse, rename or wrap).
- Task breakdown and order within each step.

## Calls made by Claude, not the owner

For the owner to check while reading:

1. A queue entry carries plain data and the songbird input is built inside the
   player, not at add time.
2. `AuxMetadata` and songbird's input types are outside this project's lint.
3. Two pull requests and two versions (v0.50.0, v0.51.0), each deployed to
   TuneTitan.
4. Walk-on themes stay songbird-only, outside the player interface.
5. Paused and repeat are answered from the queue's own state instead of the
   driver.
6. Test code is held to the same lint.
7. The lint bans songbird's track and queue types but not `EventHandler` or
   `EventContext`, which voice-wide handlers still need.
8. A gap of a few tens of milliseconds more between songs is acceptable.
9. Repeat clears when the track changes, a skip while paused plays the next
   track, and the queue itself announces a skipped or stopped track's end. All
   three are today's behaviour, written down.
