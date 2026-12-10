# One owner for the voice connection — design

Date: 2026-12-10. Follows Project 1 of cracktunes#398
(`2026-12-08-own-queue-design.md`), which gave the queue one owner. This gives
the voice connection one. It changes who may touch songbird's `Call` and
nothing a user can see. It ships before the SoundCloud spike and before
Project 2 (Lavalink).

## Intent

On 2026-12-10 production (v0.48.0) stopped hearing Discord for about two
hours. A command took the lock on songbird's `Call` and then waited for an
answer that never came. serenity's gateway loop takes the same lock for every
voice event, so the next voice event in that server stopped the whole bot.

v0.51.x removed that one path. Nothing stops the next one:

- Nobody owns the lock. songbird hands out `Arc<Mutex<Call>>` and the bot
  passes it around: `Call` is named about 130 times in 32 files of
  crack-core, crack-music and crack-types, and locked at about 50 places
  (both counts include tests; about 25 of the locks are outside them).
- Most of those places want one fact: `current_channel` is read 29 times and
  `current_connection` 4. The real work is one join, one leave, handler
  setup, and handing a track to the driver.
- Project 1's spec said the queue operations would stop taking a `Call`. They
  still take one, only to read the channel for the audit record.
- The rule that keeps it safe is a comment ("hold no Call lock", "lease
  first, Call second"). One site already breaks the spirit of it:
  `set_global_handlers_with` reads guild settings from the database while
  holding the lock.

The owner's question (2026-12-10): "this is a perfect place to apply our
ownership refactoring principle, who owns the voice lock?" The answer today is
nobody. This design makes it one module, and makes the compiler and clippy
keep it that way.

## Goals

1. One module in crack-music is the only code that names songbird's `Call` or
   its manager, `Songbird`.
2. No lock guard and no `Arc<Mutex<Call>>` ever leaves that module. Holding
   the lock across a wait becomes something the rest of the bot cannot write.
3. Everything else asks the owner in plain values: which channel, connected
   or not, join, leave, add a handler.
4. The queue operations take the queue lease and no call, as Project 1's spec
   intended.
5. `clippy.toml` enforces 1 and 2, in test code too.
6. A user sees no change.

## Non-goals

- Lavalink, `join_gateway`, or deciding how two players share one voice
  session. That is Project 2. This design only puts the session where
  Project 2 will need it: with the server, not with a player.
- Hiding the rest of songbird. `Event`, `EventHandler`, `EventContext`,
  `JoinError` and the input types stay as they are.
- A watchdog, or a timeout on taking the lock. The owner ruled the watchdog
  out ("another piece to monitor and to break"); see call 4 below for the
  timeout.
- The `/gp` clip seek, which still has no time limit. It does not hold the
  `Call` lock, so it is a separate decision.
- Any change to the songbird fork.

## Anti-goals

These would make the work a failure even if it compiled:

- A method that returns the guard, the `Arc<Mutex<Call>>`, or a public
  "run this closure on the call". That is today's design with a new name.
- A wrapper type that every site still locks for itself.
- A wait under the lock anywhere in the owner, other than songbird's own
  `join`, `deafen` and `leave`. (Checked in the fork: with serenity each of
  those only queues a gateway message; none waits on the network.)
- Changing how joins fail or clean up. That code carries the fixes for #499
  to #507 and moves as it is.

## Approaches considered

1. **A new owner type for the voice connection; the songbird player becomes
   one of its users.** Chosen by the owner on 2026-12-10 ("New voice owner,
   do it first"). The connection belongs to the server and a player belongs
   to one backend, and Project 2 puts two players in one server.
2. **The songbird player grows into the owner.** It already looks the `Call`
   up by server and has `voice_channel()`. Less new code, but join, leave and
   handlers are not playback, and a Lavalink player would then need to reach
   into the songbird player for the connection. Rejected for that reason.
3. **Keep passing the `Call`, fix the two soft spots** (move the settings read
   out of the lock, bound the `/gp` seek). A patch release. It leaves 25 lock
   sites guarded by a comment, which is how the outage happened. The owner
   chose the refactor instead.

## Design

### The pieces

A new module, `crack-music/src/music/voice.rs` (or a `voice/` directory), holds
two types. Names are the builder's to change.

- **`Voices`**: the whole process. It builds and wraps songbird's manager, so
  no other code names `Songbird`. Cheap to clone. It replaces
  `Data.songbird` and `MusicData.songbird`.
- **`Voice`**: one server. It is `Voices` plus a guild id and nothing else. It
  never stores a `Call`; each method looks the `Call` up when it runs, as
  `SongbirdPlayer`'s `Source::Guild` does today. So a `Voice` kept for hours
  cannot go stale, and anything that already has the guild id can make one.

For tests only, a `Voice` can instead wrap one offline call it was built
with. That is what `SongbirdPlayer`'s `Source::Call` is today; `Source` moves
from the player into the owner. It is needed because songbird's manager has
no way to adopt a call built elsewhere, and a test's call must be built on the
lasting scheduler (`ops::test_support`). A test `Voice` may also be told
which channel to report, as `FakePlayer` is today.

Inside the module there is one primitive: take the lock, run a closure that is
not `async`, release the lock. A closure that is not `async` cannot wait, so
the rule stops being a comment. Every method below is built on it. The join is
the one exception, because songbird's `join` is an `async fn` on `&mut Call`;
it stays inside the module with its existing comment.

### What the owner answers and does

Reads, each returning plain values (serenity's ids, not songbird's):

| Question | Today | From the owner |
|---|---|---|
| Which channel is the bot connected to here? | `connected_call(..)` then lock, about 20 sites; `voice_of`; `channel_of`; `bot_channel` | `voice.channel()`: `Some` only when the connection is complete |
| Is it connected to *this* channel? | `connected_call(.., Some(want))` | compare `voice.channel()` with `want` |
| What does songbird hold, connected or not? | raw `Songbird::get` in `/debug` | `voice.state()`: absent, registered without a connection, or connected to a channel |
| Every server songbird holds | `songbird.iter()` then a lock per call, in `remote::active_guilds`, the resume save and the metrics sampler | one snapshot from `voices`: each server with the same three-way state as `voice.state()`. The first two callers keep only the connected ones |

Changes:

| Change | Today | From the owner |
|---|---|---|
| Join | `join_deafened` + `join_permitted` in crack-core | `join_permitted(data, permit)` moves to crack-music beside the owner. It still takes a `JoinPermit` (already in crack-music), still joins deafened in two stages, still cleans up a failed join the same way. It needs only `MusicData`. Handler setup stays in crack-core and is still called by the four callers after the join |
| Leave | `disconnect(data, manager, guild, actor)` | same function, no `manager` argument. It stays the one audited way out, still takes no lease, and still reads the channel before it removes the call (the owner's raw leave returns the channel it left) |
| Voice-wide handlers | `handlers::add_global_handler(&mut *call.lock().await, ..)` | `voice.add_handler(event, handler)`, with the panic guard |
| Replace the handlers after a join | `set_global_handlers_with` locks, clears, reads settings, adds | read settings first, then one call that clears and adds under a single lock |
| Hand a track to the driver | `SongbirdPlayer::hand_over` and `play_theme_beside_queue(&mut Call, ..)` lock the call | a crate-internal method that runs a non-`async` closure on songbird's `Driver` (not the `Call`) |

The raw join and the raw leave are not callable outside the voice module. That
is done with visibility, not a lint.

The driver access keeps two existing seals intact: `voice.rs` names no track
types (those stay in `songbird_player.rs`), and `songbird_player.rs` names no
`Call`. The existing bans on `Driver::play*`, `Driver::stop` and
`Driver::add_global_event` already make that closure useless to anyone else.

### What stops carrying a call

All of these exist only to get the channel to the audit record or the view,
or to be passed on to something that does.

- **The queue lease records the channel itself.** `QueueGuard` knows its
  guild, so it gets a `Voice`, and `guard.record(action)` reads the channel
  when it records. The primitives in `music::queue` (`pause_queue`,
  `stop_queue`, `remove_at`, `move_track`, `clear_from`,
  `drain_after_current`, `shuffle_behind_current`, `force_skip_top_track`,
  the `enqueue_*` and `queue_*` functions) lose their `&Call` or
  `&Arc<Mutex<Call>>` argument and become `async` where they record.
- **`music::ops`.** `begin` still refuses with `NotConnected`, and returns
  only the lease. The `*_on` functions take the lease only. `Done` and
  `Settle` carry no call. `Surface::settle` and `status::buttons_switched`
  use their call argument only as "was it connected"; they get a plain flag.
- **The add path.** `query_modes.rs` (14 mentions), `queue_logged.rs` (8),
  `doplay.rs`, `ops/add.rs`, `QueryContext`, and the track-end handler's
  autoplay (`queue_query`, `enqueue_resolved_autoplay`,
  `enqueue_input_back`) pass the call down. Nothing below them uses it
  except the channel read in `music::queue`. They stop.
- **The player interface.** `Player::voice_channel` is removed: the channel
  is the server's, not a player's. `GuildQueue::view` asks its `Voice`.
  `SongbirdPlayer` holds a `Voice` instead of `Source`.
- **Things that keep a call.** `TrackEndHandler.call` and `GpPlayback.call`
  are replaced by the guild id they already have (or a `Voice`). The walk-on
  theme (`walk_on.rs`) holds a `Voice` where it holds a call:
  `play_theme_beside_queue` takes the `Voice`, builds the input first (that
  part does not wait), and takes the lock only to hand the track over. With
  no call registered it returns a track that never started, as it does today
  for a link that cannot be played.
  `RandomMuteHandler.call` and `DefendHandler.manager` are stored and never
  read; they go.
- **Functions that return a call.** `get_call_or_join_author`, `do_join`,
  `join_permitted`, `PoiseExt::get_call` and `get_call_guild_id` return the
  `Voice`, or nothing where the caller only wanted it to pass on.
- **`/gp end`** uses a raw `Songbird::get` so that stopping reaches a `Call`
  left behind by a failed join, because tracks used to live in the `Call`.
  They live in our queue now, so it stops our queue and needs no call. It
  never removed the leftover `Call` itself, and still does not.
- **`crack_types::SongbirdCall`**, the type alias, is deleted.

### The lock order

`lease.rs` documents "queue lease first, `Call` second". After this the `Call`
lock is a leaf: while it is held nothing waits and no other lock is taken. The
order rule still holds and can no longer be broken from outside the owner. The
comments that restate it (`lease.rs`, `status.rs`, `queue.rs`, `surface.rs`)
are rewritten to say so.

### The lint

In `clippy.toml`:

- `disallowed-types`: `songbird::Call` and `songbird::Songbird`. Only the
  voice module carries the `#[expect]`.
- `disallowed-methods`: add `Songbird::get_or_insert` and `Songbird::iter` to
  the existing bans on `get`, `join`, `join_gateway`, `remove` and `leave`.
  A type ban only catches a type that is written out; a `Call` obtained
  through inference is caught by these.
- The reasons on the existing `Call::join`, `Call::leave` and `Songbird::*`
  entries are rewritten to point at the owner.

Tests are held to the same lint. The fixtures in `ops::test_support`
(`offline_call`, `standalone_call`, the lasting scheduler) move behind the
owner: a test asks for an offline `Voice`, not a `Call`.

## Order of work

One pull request, one release (v0.52.0). Each step builds, passes the tests
and passes clippy on its own.

1. The owner, with the reads. `Data` and `MusicData` hold `Voices` (so
   `config.rs`, `Data::default`, `with_songbird` and the metrics sampler
   change here). `Queues` is built with it and gives each `GuildQueue` its
   `Voice`. Sites that only ask "which channel" or "connected?" move to it.
2. The lease records the channel. The queue primitives, `music::ops`, the
   surface and the add path stop taking a call. `Player::voice_channel` goes.
3. Join, leave, handlers and driver access move behind the owner. The fields
   and return values that carry a call go.
4. The lint goes on. The alias is deleted, the comments and `clippy.toml`
   reasons are rewritten, the changelog and version are updated.

Then TuneTitan, then (owner's go and a fresh backup) production moves from
v0.48.0 to master.

## Testing

- The owner's own tests, on offline calls: `channel()` is `None` until
  connected; `state()` tells a registered call from a connected one; clearing
  and adding handlers is one step; a track handed to the driver arrives.
- The join and leave tests that exist today (`music_utils.rs`,
  `disconnect.rs`) move with the code and keep their assertions.
- One test for the shape of the outage: with a player that never answers,
  run pause, skip, the queue view and the status read, and show that a voice
  read for the same server still returns at once.
- The audit tests keep asserting the recorded channel, now read by the lease.
- The lint is its own test: with the `#[expect]` removed from the voice
  module, clippy fails; with a `Call` named anywhere else, clippy fails.

By hand on TuneTitan before production:

- `/play` from outside voice (join), `/summon` to another channel, `/leave`.
- Being disconnected by a moderator, then `/play` again.
- The idle timeout leaving on its own.
- `/gp` start, skip, end.
- A walk-on theme with the bot absent (join, play, leave) and present (mixed).
- A restart with a queue playing (queue resume).
- The dashboard showing the bot's channel; `/debug`.
- The audit log rows still naming the voice channel.

## Risks

- **The join path.** It has a history (#499 to #507). The bodies of
  `join_deafened`, `join_permitted` and `disconnect` move unchanged and their
  tests move with them.
- **A wide diff.** About 32 files, most of it deleting an argument. Steps 1
  and 2 are mechanical; step 3 is where review should spend its time.
- **Addressing by server, not by `Call`.** A handler that used to hold one
  `Call` for its lifetime now reaches whatever connection the server has. The
  queue is already addressed that way, so stops and pauses do not change; the
  builder should check each long-lived holder (`/gp`, the track-end handler,
  the idle handler) for a case where the old `Call` being dead was relied on.
- **The lease reads the channel at record time**, not under one lock with
  the edit.
  The bot being moved between the two is the only way they differ, and the
  audit row would then name the newer channel.
- **songbird and serenity still take the lock themselves.** That is unchanged
  and outside our reach. What changes is that nothing of ours can keep them
  waiting.

## Left to the builder

- Names of the types, methods and module, and whether it is one file or a
  directory.
- Whether `Voices` hands serenity the manager as a trait object or that one
  registration site carries an `#[expect]`.
- The shape of "clear and add handlers in one step".
- A flag, an enum or nothing for "was it connected" in `Done`, `Settle` and
  the surface, as long as behaviour is unchanged.
- Which functions return a `Voice` and which return nothing.
- Where `join_permitted` and `disconnect` live inside crack-music, and the
  re-exports that keep crack-core's call sites short.
- Task breakdown within each step.

## Calls made by Claude, not the owner

For the owner to check while reading:

1. The lease reads the channel when it records, so nothing is passed down at
   all. Earlier I sketched passing the channel as a value; this removes the
   argument instead of changing its type.
2. A `Voice` is addressed by server and never stores a `Call`.
3. `Player::voice_channel` is removed from the player interface.
4. No timeout on taking the lock. With one owner, nothing of ours holds it
   across a wait, so a timeout would guard only against songbird itself, and
   "which channel" would then have a third answer ("unknown") that every
   caller must handle.
5. `Songbird`, the manager type, is banned as well as `Call`, and `Voices`
   builds it.
6. One pull request and one version (v0.52.0), not two.
7. `join_permitted` moves from crack-core to crack-music.
8. The songbird player reaches the driver through a closure on `Driver`, so
   it never sees the `Call`.
9. Two fields that are stored and never read are deleted
   (`RandomMuteHandler.call`, `DefendHandler.manager`).
10. The `/gp` clip seek's missing time limit is left out of this work.
