# Queues that belong to people

Status: approved by the owner, 2026-12-29, to build and take to TuneTitan. Follows `/playlist` (#760).

## Why

The owner, 2026-12-29: "each user has *a* queue globally". Someone leaves a
voice channel, joins another, and wants their music there. And, more than any
one feature: "with the lists, or queues, whatever, as the first class object we
will be able to much more easily change these semantics as they're all in terms
of the same basic operations."

So the goal is a small set of operations on queues that everything else is made
of. The behaviours below are the first ones built from them, not the last.

## Words

- **Queue**: one person's songs, in order, with a name. In a server it is every
  waiting song that person asked for, wherever others have moved it. Moving a
  song into someone else's block still changes whose turn it plays in, and never
  whose it is. Playing uses a queue up.
- **Playlist**: a saved list. Playing one copies its songs into a queue and
  never changes it.
- **Slot**: the front of a person's list of queues, and the only one that can
  play. The others wait behind it, newest first. The list holds 2; the number
  is one setting, and nothing may assume it is 2.
- **Active / parked**: a queue is active in one server, or parked on its owner's
  account.
- **Image**: a copy of a queue, left in a server. It names its owner, is in
  nobody's slot, and is never parked. It is **locked** when a moderator stickied
  it, and **loose** when the server leaves one for everybody.

## Always true

1. Only the queue in the slot can be active, and in one server only.
2. A song that waits is in one place: a server's list, or a parked queue. Only
   `copy` makes a second.
3. Its owner was in voice in that server when they played, or may play there
   without being in voice (a server setting).
4. A locked image is never added to or reordered, and none of its songs is
   removed alone: `/remove`, `/movesong` and the dashboard refuse, and a shuffle
   leaves it where it is. It plays, can be skipped like any song, runs out, or is
   ended whole.
5. A queue disappears only when it is used up, its owner destroys it, or it
   falls off the end of the full list.

## Operations

| Operation | Does |
|---|---|
| `create`, `rename`, `destroy` | on the owner's list of queues |
| `add`, `remove` | songs of one queue, active or parked |
| `lift` | takes a person's waiting songs out of a server, in order |
| `put_down` | gives a server a person's songs, as that person's turn |
| `park`, `take` | stores a queue on the account, and reads it back |
| `copy`, `end` | makes an image, and ends one |

Everything else is composed:

| Behaviour | Made of |
|---|---|
| save to account | lift, park |
| load here | take, put_down, end (an image of it here, if any) |
| move here | lift, park, take, put_down |
| any of these, from a place where the queue is sticky | copy first |
| reclaim | end |

`move` always passes through the account, so it never holds two servers' queues
at once. The bot's memory is the truth and changes in one step; the database gets
a copy. When a write fails, the queues stay as they are in memory and are written
again later, so no move is ever undone.

**The song that is playing** goes along when it is its owner's own, and picks up
where it was (the owner, 2026-12-30: "we should default to bringing the current
playing song if it's your song that's playing"). The room it leaves goes on to its
next song. It starts again a few seconds early, so nothing is missed; one with
only seconds left is finished, and stays. Where the room is already playing, it
waits its turn and starts from its place then. Somebody else's song, an upload, a
paid one and a game's stay. With a copy left behind, the room's copy plays on.
`/clear` lets the current song finish, so that one stays too.

It goes when its owner takes the queue somewhere, and is saved when the room
ends (`/stop`, `/leave`, a kick, a game). When the owner has only left voice,
nobody hears it elsewhere, so after the 2 minutes the waiting songs are saved
and the song finishes in the room (the owner, 2026-12-30). Taking the queue
somewhere before it ends still brings it, from where it is then. Once it has
ended it was played, and isn't in the saved queue.

**Rules stay out of the operations.** When something happens (a `/play`, someone
leaving), one place, the policy, decides which operations to run, from settings
and plain facts. It touches no queue itself. The 2 minutes, the limit, add or
overwrite, and who may sticky are all values there.

## Behaviour

**Playing** (`/play`, `/playlist play`, `/aa saved`, the dashboard):

| The slot is | nothing asked for | songs asked for |
|---|---|---|
| active here | resume if paused, as now | added to the end |
| active in another server | moved here | moved here, then added to the end |
| parked | loaded here | a new queue starts in front; the old one moves back |
| empty | "nothing to play", as now | a new queue starts |

When the slot's queue is used up, the next queue takes the slot, parked. It does
not start by itself.

**Leaving.** Two minutes after someone leaves the bot's voice channel, their
queue is parked; a song of theirs that is playing finishes. Coming back in time changes nothing. Joining the bot's channel in another server never starts music by
itself.

**Sticky.** It applies however the queue leaves: after the 2 minutes, saved, or
moved. A server's setting is one of:
- *Off*: songs go with their owner.
- *Moderators*: they can sticky a queue while it is there, the 2 minutes
  included. It leaves a locked image.
- *Always*: every queue leaves a loose image, which people can edit, skip and
  clear as they can any songs today. A moderator can still lock one.

The owner can reclaim an image of either kind. Only its owner or a moderator can
end a locked one. Loading a queue into a server that has its image ends the image. The queue is as its owner has it: songs the image has played meanwhile are
still in it. When the image is playing the very song the queue starts with, that
song plays on and is the owner's again, so the room doesn't hear it twice.

**Clearing the room.** `/clear`, `/stop` and `/leave` empty the server's list, as
today; `/clear` lets the current song finish. The queue of whoever ran them is
destroyed. Everyone else's is parked, and the reply says so. When the bot is
disconnected or leaves by itself, everyone's is parked. Loose images end. A
locked one ends with the bot's leaving, or when a moderator clears.

**The queue behind.** `/myqueue switch` brings a waiting queue to the front. One
that was active is parked first.

## Edges

- **Still loading**: lifted as what was asked for, and looked up again when put
  down.
- **Uploaded files** have no lasting link. They stay and play out, and the owner
  is told how many didn't come along.
- **Paid plays** (`/shop`) are bought for that room. They stay, and share its
  fate as today. The queue has to be able to tell one, which it can't yet.
- **Autoplay's picks and game songs** are nobody's. During a game nothing is
  lifted or put down there. A queue due to leave stays silent, has given up the
  slot, and is parked when the game ends.
- **Restart**: active queues come back as they do today, images still images.
  When the bot decides not to resume a room, each queue is parked and not thrown
  away. The 2 minutes start again for owners who are gone.
- **Crash**: active queues are written down as they change, at most every 30
  seconds, and are found parked after a crash. What the database had not yet been
  told is as it last heard: a queue may come back with a few songs already played,
  never with fewer than it had then.
- **No database**: a queue that would be parked stays where it is, as today.

## Defaults

- CrackTunes starts with *always* sticky, with loose images. Rooms work as they
  do now, and people gain a queue that comes with them. TuneTitan starts with
  *moderators*.
- Playing without being in voice stays allowed for everyone, as today, until a
  server limits it. Such a queue leaves when it is saved or moved, as there is
  no leaving to time.
- "Moderator" means Manage Server or Move Members.
- The commands live under `/myqueue`, as `/queue` shows the server's: `show`,
  `new`, `save`, `here`, `switch`, `rename`, `remove`, `clear`, `sticky`,
  `reclaim`.

## Approaches

- **A. The server's list stays the truth while a queue is in it. Chosen by the
  owner.** A queue is lifted out and put down. Play order, `/movesong`, "play
  next", skipping and round robin stay as they are.
- **B. People's queues hold the songs, the server only mixes them.** Songs put
  between other people's still need an order kept by the server, so there would
  be two truths, and the playing code would be rewritten.
- **C. Save on leaving, restore on joining.** Quickest, with no slot. "One active
  queue" would be checked in every command, and sticky and move would each be a
  special case.

## Order of work

1. **Operations and slot.** All the operations exist and are tested, and every
   way of adding songs goes through the slot. The policy still answers as the bot
   behaves today, two servers at once included, so nobody notices. *Always true*
   1 and 3 start to hold in step 2.
2. **Moving.** The playing, leaving and clearing rules, restart and crash, and
   `/myqueue`.
3. **Sticky.** Images, reclaiming and the settings.

Each ships on its own, TuneTitan first.

## How it is checked

- Long random runs of operations by several people in several servers, checking
  *Always true* after each step, and that no song is lost or doubled.
- The policy is a table: every row above is a test, with no queue and no Discord.
- Adding songs without going through the slot must not compile. Games, paid
  plays and autoplay have their own named way in.

## Goals, and what is left out

- **Failure would be**: losing someone's queue; music starting in a room nobody
  asked it to; a room going quiet because one person left, on a server that did
  not choose that.
- **Not now**: sharing a queue, queues owned by several people, saving a queue as
  a playlist (#205, easy afterwards).

## Left to the builder

Names of types and modules, the tables (parked queues can follow
`queue_snapshot`, which already stores songs with their blocks), wording of
replies, and how a loading place keeps what was asked for. Lock order is fixed:
a person's lock before a server's, and never two servers' at once.
