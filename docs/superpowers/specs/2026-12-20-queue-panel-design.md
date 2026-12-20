# The queue message as a per-server panel

## Intent

The queue message should live as long as the thing it shows: one per server,
there while the server has a queue, always current, with buttons that always
work. Today it is a reply to one `/queue` call with its own hour-long button
loop; every call adds another, each is redrawn on every change, and their
buttons die with the loop or a restart. On 2026-12-20, with four open and
several playlists loading, a redraw took 1 to 8.8 seconds.

The now-playing status already has the right shape (`messaging/status.rs`: one
tracked message per server behind a transport; `messaging/buttons.rs`: button
ids that carry their intent, handled by one global handler). This design gives
the queue message the same shape and pulls the shared part out so the next
per-server message can reuse it.

## Goals

- At most one queue message per server.
- Redraws edit it in place; at most one redraw in flight per server.
- Buttons work for as long as the message exists, including after a restart.
- A shared "panel" piece that both the status and the queue message use.

## Non-goals

- No change to what the full or collapsed views show.
- No change to how the now-playing status behaves (it moves onto the shared
  piece with its behaviour and tests unchanged).
- The queue message does not float. Only `/queue` moves it.
- Other old-style button loops (`/gp`, command registration, the paging helpers
  in `utils.rs`) are not moved in this change.

## Anti-goal

Two messages that both try to be the newest in the channel. The status floats;
if the queue message floated too, each would see the other as "something posted
since" and they would delete and repost each other on every track change.

## Behaviour

- **`/queue`**: the command's reply becomes the server's queue message, in the
  server's default form (`/queueview`), page 1. The previous queue message, if
  any, is deleted (already gone or not deletable: ignored). So `/queue` moves
  the queue to the bottom of the chat; nothing else does.
- **Redraw** (track ends, queue changes, playlist loading, a button press):
  edits the tracked message in place, in its current page and form. If the
  message is gone (deleted by hand or `/clean`), the server has no queue
  message until the next `/queue`; nothing is reposted.
- **One redraw at a time**: a redraw asked for while one is in flight does not
  start a second. When the one in flight finishes, exactly one more runs, from
  the queue as it is then. The caller whose request was folded in returns at
  once.
- **Buttons**: ids start with `q:` and carry what the press should lead to:
  `q:first`, `q:prev:<page>`, `q:next:<page>`, `q:last`, `q:collapse:<page>`,
  `q:expand:<page>` (`<page>` is the zero-based page to show; ids in one
  message are distinct). One global handler answers every press by updating
  the pressed message. Labels are unchanged.
- **After a restart** the bot no longer knows which message was the queue
  message. A press on one adopts it as the server's queue message if the
  server has none; if the server has a different one, the pressed message is
  updated that once and not adopted.
- **Nothing playing**: the message shows the existing "nothing is playing"
  card and stays tracked. There is no "queue expired" state any more.
- **Who may press**: anyone who can see the message, as today (paging and the
  form change nothing but the message).

## Approaches considered

1. **Shared panel + stateless buttons** (chosen by the owner): above.
2. **Keep the per-call loops, delete the old message on each `/queue`, and
   coalesce redraws.** Smaller, but keeps the hour-long loops, the expiry, the
   per-message state lock and the press/redraw guard, and deletes and reposts
   where an edit would do.
3. **Make the queue message float like the status.** Rejected: the anti-goal.

## Decided details

- The shared piece is `crack-core/src/messaging/panel.rs`: the tracked message
  (channel + id), "is it still the newest" placement, and the put/edit/delete
  against the transport with the error handling `status.rs` has today.
- The queue panel's per-server state (tracked message, page, form, redraw
  in-flight/dirty flags) lives in `Data` beside `status_slots`, not in
  `crack-guild`'s `GuildCache`. `GuildCache.queue_messages`,
  `QueueMessageState` there, `forget_queue_message`, the per-call collector
  loop, the "expired" card and the listener added on every `/queue` are
  removed.

## Left to the builder

- The exact split between `panel.rs` and `status.rs`, as long as every existing
  status test passes unchanged in meaning.
- How the coalescing is held (flags under the slot lock, a small task, etc.),
  as long as no lock is held across a Discord call.
