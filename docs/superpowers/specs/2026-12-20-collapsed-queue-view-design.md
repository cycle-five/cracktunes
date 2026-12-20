# Collapsed queue view

## Intent

The queue message lists every upcoming track, ten to a page. With several
people's playlists taking turns, what a listener wants to know is smaller:
whose turn comes when, what plays next, how far through the queue we are and
how long is left. The collapsed view shows that and nothing else.

## Goals

- A second form of the queue message, "collapsed", beside today's "full" one.
- A button on the queue message that flips that one message between the two.
- A per-server setting for the form a new queue message starts in, with a
  bot-wide default.

## Non-goals

- No change to the full view's content or paging.
- No change to the now-playing message.
- The button does not change the server's setting, and the setting does not
  change messages already posted.

## What the collapsed view shows

```
Now playing
  Song A • 2:10 / 3:45 • @alice

Up next
  Song B • 4:02 • @bob

Turn order
  1. @bob     07/50   Song B
  2. @carol   01/11   Song C
  3. @alice   07/10   Song D

Track 14 of 71 • 4 h 12 m total • 3 h 50 m remaining
[ Expand ]
```

- **Turn order:** one line per person with tracks still to play, in the order
  their next track will play. Each line: the person, the place of their next
  track among their own tracks (played + 1, of played + remaining, summed over
  their blocks still in the queue), and that track's title. In linear mode the
  same lines appear, ordered by each person's first upcoming track. Autoplay's
  tracks show as "Autoplay". At most 10 lines, then "and N more".
- **Bottom line:** the current track's place in the whole queue (tracks played
  from blocks still in the queue + 1, of played + current + upcoming), the
  total length of all of those, and the time remaining (rest of the current
  track plus everything upcoming).
- A track still loading has no length. While any is loading, the two times are
  prefixed "at least".
- A person's next track that is still loading shows "loading…" for its title.
- Nothing playing: the same "nothing is playing" text as the full view, no
  turn order, no bottom line.

## The button

- Full view: the four paging buttons plus a fifth, "Collapse" (five is
  Discord's limit for one row).
- Collapsed view: one button, "Expand". Expanding returns to the page the
  message was on.
- The form is kept per message, beside its page number, so the redraw as
  tracks end and as playlists load keeps each message in its own form.

## The setting

- `guild_settings.queue_view TEXT NULL`: `full`, `collapsed`, or NULL for "not
  chosen". Same shape as `play_mode`, so an older release can run against the
  migrated table.
- Bot-wide default from `QUEUE_VIEW` (`full` or `collapsed`; unset or
  unreadable means `full`).
- `/queueview [full|collapsed|default]`: with no argument it says the current
  form and whether it is the server's choice or the bot's default; with one it
  sets it. Same permissions and reply style as `/playmode`.

## Approaches considered

1. **A second builder beside `create_queue_embed`, chosen per message**
   (picked). Both `/queue` and the self-redrawing message already go through
   one builder and one button row; the form becomes a field beside the page.
   Smallest change, and the full view is untouched.
2. **A separate `/queue compact` command and message type.** No toggle on an
   existing message, and two sets of bookkeeping for live messages.
3. **Collapse the full view's tracks into per-block groups instead.** A
   different feature (a grouped track list); it does not give the turn order
   or the totals.

## Left to the builder

- Where the pure "collapsed summary" computation lives (it needs the queue
  view's entries, its blocks and the current playback position; it should be
  a pure function tested without Discord).
- Exact wording of the time figures, following the existing duration helpers.

## Tests the design implies

- Turn order in round-robin and in linear mode; a person with two blocks.
- Counts after some tracks have played and after a removal.
- "At least" while a track is loading; a loading next track.
- Empty queue; more than 10 people.
- Toggle keeps the page; a redraw keeps each message's form.
- Setting: unset uses the bot default; set overrides; `default` clears.
