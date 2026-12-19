# Queue blocks, an immediate `/play`, and round-robin — design

Date: 2026-12-19. Ships as v0.54.0. Deployed first to TuneTitan only.

## Intent

The owner, 2026-12-18/19, in three steps:

1. `/play` makes people wait for work they do not care about yet. "It's better
   to lie and say we queued it ... rather than make them wait for something
   which they won't care about for at least three minutes usually." Order is
   set by "who got the write lock first". A normal resolve is 8-15 s cold; a
   link the Lavalink node has to rescue was 97 s before v0.53.2.
2. What a `/play` queued should stay a first-class object: "someone plays a
   whole playlist ... it remembers ... where that 'block' is", so that later a
   whole playlist can be removed in one command. "Each block is like its own
   queue and has its own cur, next, prev."
3. A play mode built on that: "I put a playlist on and everyone groans because
   of course it's 5 hours of sea shanties ... if someone else puts a song on
   it'll play that next right now, and then go back to my huge block of sea
   shanties and continue where it left off", and two people with playlists "go
   back and forth round robin playing off each other's queues".

## Goals

1. Every track in the queue belongs to a **block**: what one request queued (a
   single track, a playlist, a listing), with its owner, a label, the tracks it
   has played and the tracks it still holds.
2. `/play` of a single track reserves its place under the queue lease and says
   "Queued" at once. The resolve that exists today runs after the reply.
3. A per-guild **play mode**: `linear` (today's order) or `round_robin` (one
   turn per person). The bot-wide default comes from the environment; TuneTitan
   sets it to `round_robin`, CrackTunes leaves it `linear`.
4. Blocks keep what they have played, and the queue can step back to it. No
   command uses that yet.

## Non-goals

- Block commands (remove a block, list blocks, the "previous" command). Piece 4,
  a later spec.
- The setting that stops a moved track joining the block it is moved into.
  Deferred to piece 4 (owner told 2026-12-19). Joining is the only behaviour
  here.
- Making the playlist *listing fetch* immediate. A playlist still fetches its
  listing before the first track is queued; it already reports progress.
- Any change to the dashboard's own types beyond what keeps it compiling and
  correct. It shows the play order it is given.
- Saving played history across a restart.

## Anti-goals

- A track the bot said it queued that `/queue` does not show.
- A pending track that never resolves and can never be removed.
- Round-robin changing anything a `linear` guild can observe.
- A paid shop play charged for a track that never queued.

## Approaches

**A. Flat list with a block tag; the mode is a rule for reading it (chosen).**
The queue keeps the one ordered list it has today. Each item carries its
block's id, and a block is a small record beside the list. `linear` plays the
list in order. `round_robin` splits the same list into one lane per block owner
and takes turns between lanes. Every existing change (insert, remove, move,
shuffle, drain) keeps working on the list, and the saved queue stays a list.

**B. A list of blocks, each a list with a cursor.** The natural picture of "each
block is its own queue". But `linear` needs a single track played "next" in the
middle of a playlist, moves between blocks and a whole-queue shuffle, and each
of those needs block splitting or special cases. Every index-based caller
(`/remove`, `/movesong`, `/skip n`, the dashboard move, the audit log) would
need rewriting.

**C. Two structures, one per mode.** Rejected: two sources of truth for order.

A gives a block everything the owner asked of it: its upcoming tracks are the
list items carrying its id, in list order; its played tracks are kept on its
record; "where it left off" is its first remaining item. The owner chose
"reserve, then fill" for `/play` (their option A) and per-person turns on
2026-12-19; the choice of representation is ours.

## The model (crack-music, `guild_queue.rs`)

### Storage and play order

- `State.entries` stays a `VecDeque<Item>`; `[0]` is still the current entry.
  This is **storage order**.
- **Play order** is what readers get: `entries()`, `view()`, `len()` and every
  index a caller passes are in play order. In `linear` it equals storage order.
  In `round_robin` it is computed from storage order (below). Index `0` is the
  current entry in both.
- Every index-taking change (`remove_at`, `move_entry`, `drain`, `insert_at`)
  takes play-order indices and maps them to items by id before it edits
  storage.
- `Item` gains `block: Uuid` and becomes either ready (`link`, `warm`) or
  **pending** (no link yet).

### Blocks

```
Block { id, owner: Option<Requester>, label: String, loading: bool,
        played: Vec<Played> }
```

- One block per insert call: `push_back`/`insert_at` of N entries makes one
  block. The caller passes the label (the query text, playlist title or link);
  the queue falls back to the first entry's title.
- `owner` is the requester of the request. Autoplay and anything with no
  requester share one owner, `Requester::Auto`.
- `loading` is true while a request may still add to the block (a playlist
  between chunks, a pending single track). `append_to(block, entries)` inserts
  in storage directly after the block's last remaining item, so a later `/play`
  never lands in the middle of a playlist that is still loading. This fixes
  today's interleave between 24-track chunks.
- `played` holds the entry and link of each of the block's tracks that ended,
  oldest first. The whole queue keeps at most 200 played tracks; the oldest are
  dropped first. A block with no remaining items, not loading and no played
  tracks left is dropped.
- A read API exposes blocks: `blocks() -> Vec<BlockView>` with id, owner,
  label, loading, played entries, and the ids of remaining items in order.
  From it a caller derives a block's previous, current and next.

### Stepping back

`previous()` takes the most recently played track of the current entry's block
(or, if that block has none, the most recently played in the queue), re-inserts
it in the same block and makes it current; the entry that was current becomes
the block's next. No command calls it in this project; tests do.

### Round-robin order

- A **lane** is the storage-order sequence of remaining items whose block has a
  given owner.
- `State.turns` is the list of owners in the order each first had an item. An
  owner is appended when it gains an item and is not in the list; it is removed
  when it has no item left and its track is not current. A newcomer therefore
  joins at the end of the round.
- Play order: the current entry, then repeatedly, starting with the owner after
  the current entry's owner in `turns` and wrapping, each owner with a
  non-empty lane contributes its lane's next item, until every lane is empty.
- When the current entry ends or is removed, the first entry of the play order
  becomes current (it is moved to storage `[0]`).
- "Play next" is today's insert at index 1. In `round_robin` it is inserted at
  the front of its owner's lane, so it is that person's next turn, not everyone
  else's.
- A moved track **joins the block of the entry at its target position** (the
  entry it lands in front of; the entry before it when moved to the end). It
  is placed in storage directly before that entry (after it, at the end). Its
  `requester` is unchanged; its lane is the block owner's. This holds in both
  modes; in `linear` it changes only the block id.
- Shuffle: `linear` shuffles all upcoming entries, as today. `round_robin`
  shuffles within each block: it permutes each block's remaining items among
  the storage slots that block holds.
- Changing the mode never reorders storage. Switching to `linear` plays storage
  order.

### Pending entries

- `reserve(owner, label, at)` inserts one pending item in a new loading block
  and returns a `Reservation` holding the queue and the item id. `at` is back
  or next, as for any insert.
- `Reservation::fill(NewEntry)` makes the item ready, keeping its id and place,
  and clears the block's `loading`. It returns `false` if the item is gone (it
  was removed or skipped while pending); the caller then drops what it resolved.
- `Reservation::fail()` removes the item. Dropping an unfilled `Reservation`
  does the same, so a cancelled or panicked command leaves nothing behind.
- A pending entry is in the play order and is counted, shown, removable and
  movable like any entry. Its `QueueEntry` has the label as title and no
  duration. Readers can tell it is pending (the builder chooses between a field
  on `QueueEntry` and a set on `QueueView`; every renderer must show
  "loading…" for it).
- The player is never given a pending entry. `reconcile` plays the first
  **ready** entry of the play order; if the front of storage is pending and a
  ready entry exists, that ready entry becomes current and the pending one
  stays first in line. If every entry is pending, nothing plays until a fill;
  the pending front is the current entry and `playback()` is `None` for it.
- Only a ready entry is prepared as "next".

## `/play` (crack-core)

Single link, keywords, file attachment, and the track picked from the
interactive search, in both `Mode::End` and `Mode::Next`:

1. Join voice, send the placeholder, classify the query (unchanged).
2. Take the lease; apply the guild's play mode; `reserve`; record the audit
   row; drop the lease.
3. Edit the placeholder into a pending card: "Queued", the label, "loading…".
4. Resolve exactly as today: `ct_client`, the `ready_query` fallback, the
   Lavalink rescue and its notice.
5. On success `fill`, then edit the reply into today's result card, built from
   the entry's id rather than its index (see below). If `fill` returns `false`
   the reply says the track was removed before it loaded.
6. On failure `fail`, and the error replaces the reply as today
   (`discard_on_err`).

The command stays one future: nothing is detached, so the reply handle, the
permission note and the now-playing status work as they do now, and
`play_core` still returns once the outcome is known. `queued_outcome` therefore
still decides paid plays correctly: the id is present after a fill and absent
after a failure. The shop's charge is settled after `play_core` returns, as
today.

Playlists and listings (`Mode::End`): the first insert creates the block with
`loading` set; each later chunk uses `append_to`; the block stops loading when
the last chunk is in, or on error. `Mode::Next` playlists stay one insert, one
block. The play reply for these is unchanged.

Other inserts (autoplay, the dashboard add, restore, the `gp` game clip) are
ready inserts and each call makes one block.

### Replies no longer index the queue

`build_play_message` reads `entries[1]`, `entries[len-1]` and `entries[0]`.
Under round-robin the new track is not at a fixed index. The card is built
from the id of the entry this command queued, and "time until it plays" sums
the durations of the entries ahead of it in play order, plus what is left of
the current one. A pending entry ahead counts as zero and the card says the
estimate is approximate only if that is cheap; otherwise it is silent.

## The play mode setting

- `PlayMode { Linear, RoundRobin }` in crack-music, `FromStr`/`Display` as
  `linear` and `round_robin`.
- Bot default: environment variable `QUEUE_PLAY_MODE`, read through an injected
  `env` closure like `LAVALINK_ROUTE`. Unset is `linear`; a bad value logs and
  is `linear`.
- Per guild: migration adds `play_mode TEXT NULL` to `guild_settings` (`NULL`
  means the bot default), following the `ephemeral_replies` path end to end,
  including the byte-for-byte copy in `crack-core/test_migrations/` and the
  regenerated `.sqlx/`.
- Command: `/playmode [mode]`, admin-only like `/ephemeral`. With no argument
  it reports the guild's mode and whether it is the default; with one it sets
  it; `default` clears it. It applies the mode to the live queue at once.
- The effective mode is applied to a guild's queue whenever crack-core takes
  the queue lease, so every path (commands, dashboard, restore) sees it.
- While the `gp` game owns playback the queue behaves as `linear`.

## Saved queue

`SnapshotTrack` gains `#[serde(default)] block: Option<Uuid>` and
`#[serde(default)] block_label: Option<String>`, and `#[serde(default)]
block_owner`. Save writes storage order (a new read; play order is not what is
saved) and skips pending entries. Restore rebuilds blocks by `block` id; a
track with none becomes a block of one. Old rows load unchanged. No migration:
the column is JSONB.

## Deployment

- homelab: pass `QUEUE_PLAY_MODE` through in both compose files; set
  `QUEUE_PLAY_MODE=round_robin` in `.env.tunetitan` only.
- The migrate image runs before the bot, as today.
- CrackTunes stays on v0.53.2 until TuneTitan has had use.

## Testing

- `guild_queue.rs` unit tests with `FakePlayer`, for each rule above: block
  creation and `append_to`; play order in both modes including the worked
  example below; turns joining and leaving; play-next per lane; move-joins;
  both shuffles; pending reserve/fill/fail/drop, a pending front with a ready
  entry behind it, and all-pending; played history, its cap and `previous()`;
  that a `linear` queue sends the player exactly the commands it sends today
  for the existing scenarios (the existing tests stay green unedited where
  they do not construct entries).
- Worked example (round-robin). A queues playlist a1 a2 a3 while nothing
  plays; a1 is current. B queues b1; C queues playlist c1 c2. Play order:
  a1, b1, c1, a2, c2, a3. B then queues b2 while b1 plays: order after b1 is
  c1, a2, b2, c2, a3.
- `/play` logic that is testable without Discord is pulled into functions over
  `Data`, as the existing `time_until_play_tests` do.
- Snapshot round trip with and without block fields.
- Settings: the `from_env`-style pure function and the DB round trip.

## Left to the builder

- Whether pending is a `QueueEntry` field or a `QueueView` set.
- The exact shape of `BlockView` and the names of the new functions.
- How `clippy.toml`'s ban list and `music::ops` wrappers grow to cover
  `reserve`, `append_to`, `previous` and the mode setter.
- Wording of the pending card and of `/playmode`'s replies.
- Audit actions for a reservation and a fill.

## Rulings after the builder check (2026-12-19)

1. **What counts as played.** A track joins its block's `played` when it ended
   naturally or was skipped while it was the current, ready entry. A track that
   errored, was removed while upcoming, was pending, or left through `stop_all`
   does not. `previous()` therefore never brings back a dead link.
2. **`fill` and `fail` take the lease.** They are `music::ops` wrappers that
   take the queue lease as `PlaybackOwner::Free`, record the audit row and then
   edit the queue. If a game owns playback the fill is refused: the reservation
   is removed and the reply says a game is in progress. Only the `Drop` cleanup
   of an abandoned reservation edits the queue without the lease; it removes a
   pending item and nothing else.
3. **Paid plays.** A track removed while pending was never queued:
   `queued_outcome` reports `NothingQueued` and the shop refunds. The id-set
   diff stays as it is.
4. **A pending entry never departs.** Removing, skipping or failing a pending
   entry, current or not, takes it out of the list at once: it is not put in
   `departing`, nothing is announced, and no `Stop` is sent. If that empties the
   queue there is no end-of-queue handling (no "Finished", no autoplay): no
   track ended. The track-end handler treats a pending current entry as nothing
   playing yet and posts no now-playing status for it.
   `/play` posts the now-playing status after a fill when the filled entry is
   the current entry; this replaces the `was_empty` test for single tracks.
5. **Where the mode lives.** `State` stores the mode; events use the stored
   value. crack-core sets it when it takes the lease, from the guild's setting,
   falling back to the environment default when the guild has no settings row
   or there is no database. A setting change that races a lease is allowed to
   apply one operation late.
6. **Snapshot encoding.** `block_owner` is `Option<i64>` with the same encoding
   as `requester` (1 is auto). Saved tracks are in storage order and `[0]` is
   the current entry on restore; the doc comment on `QueueSnapshot.tracks` is
   corrected to say so.
