# Lavalink beside songbird, chosen per track — design

Date: 2026-12-15. Project 2 of cracktunes#398. Builds on Project 1's own queue
(`2026-12-08-own-queue-design.md`) and the voice owner
(`2026-12-10-voice-owner-design.md`).

## Intent

The 2026-12-07 spike found that age-gated YouTube plays only through Lavalink
with a signed-in account. The owner, 2026-12-15: "lavalink is the standard,
maintained, working solution and the landscape changes so often it's the right
call generally so we need to support it." The node runs beside the bot, with
the YouTube plugin and a residential sticky proxy of its own.

## What changes

The queue does not. `GuildQueue` still drives one `Player` per guild. That
player is now a `RoutedPlayer`, which sends each track to one of two players:

- `SongbirdPlayer`, as before.
- `LavalinkPlayer`, new: plays a track on a Lavalink v4 node.

When no node is configured (`LAVALINK_HOST` unset) or the route is `off`, the
factory returns the songbird player alone, exactly as before.

## Decisions (mine, stated so they can be overruled)

1. **Our own small client, not `lavalink-rs`.** We need six REST calls and four
   websocket messages. `lavalink-rs` brings its own player and queue model,
   a hyper stack and an optional serenity 0.12 dependency; the bot is on
   serenity `next`. The client is typed serde over reqwest (already used) and
   tokio-tungstenite 0.28 with the same features serenity builds, so the
   change adds no crate to the lock file.
2. **Per-track choice by link** (`LAVALINK_ROUTE`):
   - `youtube` (default): YouTube links and searches on Lavalink; Discord
     attachments and other links on songbird.
   - `fallback`: everything on songbird.
   - `all`: everything on Lavalink.
   - `off`: no Lavalink.
   A track meant for Lavalink plays on songbird, with a warning, while the
   node is not connected. In every route but `off`, a songbird track that
   fails with a YouTube login or age gate (the same phrases as the
   residential proxy fallback, after it has had its tries) is played again on
   Lavalink, once, under the same queue entry. The queue sees one track.
3. **songbird lends the voice session.** The bot stays joined through
   songbird's `Call`. Before Lavalink's first track, the voice owner reads the
   connection (endpoint, session id, token, channel), disconnects songbird's
   driver from it (`Driver::leave`, not `Call::leave`), and hands it to the
   node. When a songbird track is next, the router destroys the node's player
   and the voice owner reconnects songbird's driver to the same connection.
   `Voice::lend_session`, `reclaim_session` and `is_lent` are the only new
   ways in, and they stay inside the voice owner.
4. **Walk-on themes** are mixed by songbird. While Lavalink holds the voice
   there is no songbird connection to mix into, so a theme bought then is not
   started and is refunded as unplayable, as a theme with a bad link is.
5. **The idle timeout** counts a queue whose current track plays on Lavalink
   as playing.
6. **Events keep the songbird player's contract.** Each track carries the
   queue entry's id as Lavalink `userData`. `TrackStart` is `Playable`; an
   exception is `Errored`, and the node's end that follows is
   `Ended(Failed)`; `stop` reports `Ended(Stopped)` itself, at once, and the
   node's later end is ignored. Play time is the position (the node reports
   no separate play time).
7. **Losing the node or the voice** ends the current track as broken off and
   gives the voice back to songbird, so the queue moves on: the node's
   session lost (it restarted and did not resume), or the node's voice socket
   closed (Discord moved the voice server, or kicked the bot). The node is
   asked to keep players for 60 s across a websocket blip, and the client
   resumes its session when it reconnects.

## Configuration

| variable | meaning |
|---|---|
| `LAVALINK_HOST` | the node's host; unset: no Lavalink |
| `LAVALINK_PORT` | default 2333 |
| `LAVALINK_PASSWORD` | secret; only ever in the `Authorization` header |
| `LAVALINK_SECURE` | `true` for https/wss |
| `LAVALINK_ROUTE` | `youtube` (default), `fallback`, `all`, `off` |

The websocket connects from the first `Ready`, with the bot's user id.

## Not done here

- A load that fails on Lavalink does not retry as a title search, and a
  Lavalink failure does not fall back to songbird; both end the track.
- songbird reconnects by itself when Discord moves the voice server; that
  takes the session back from the node mid-track (decision 7).
- Whether the node supports Discord's voice encryption (DAVE) is the node's
  version, not this client; the client sends the channel id DAVE needs.
- No live test in the default suite. The live check is a run against the
  bots VM node with its address and password in the bot's env file.

## Files

- `crack-music/src/music/lavalink/model.rs`: the v4 protocol types.
- `crack-music/src/music/lavalink/node.rs`: REST and websocket (`NodeApi`).
- `crack-music/src/music/lavalink/player.rs`: `LavalinkPlayer`.
- `crack-music/src/music/lavalink/router.rs`: `RoutedPlayer`, `Route`.
- `crack-music/src/music/lavalink/mod.rs`: settings and the player factory.
- `crack-music/src/music/voice/mod.rs`: lend and reclaim.
