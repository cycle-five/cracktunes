# `/playlist`: saved playlists

Issue: #753. Status: approved to build by the owner, 2026-12-28 ("design, plan
and build /playlist to PR").

## Why

A person saves a named list of songs once and plays it whenever they like, on
any server. The commands existed until v0.4.0 and were always meant to return.

## What it does

| Command | Does |
|---|---|
| `/playlist create <name>` | Makes an empty list |
| `/playlist addto <name>` | Adds the song that's playing, making the list if needed |
| `/playlist list` | Shows your lists and how many songs each has |
| `/playlist get <name>` | Shows the songs in a list |
| `/playlist play <name>` | Queues a list |
| `/playlist delete <name>` | Deletes a list |
| `/playlist loadspotify <link> <name>` | Saves a Spotify playlist, album or track as a new list |

`play` replaces the old `pplay`. Every `<name>` for an existing list
autocompletes from the caller's own lists.

## Rules

- **Lists are private.** Every query takes the caller's id, there is no lookup
  by playlist number, and every reply is seen by the caller alone. A list
  called "2024" is found by that name. So the commands are slash-only: a text
  command cannot be answered privately.
- **One list per name, per person, ignoring case.** Every write that makes or
  changes a list first locks the person's `user` row, as `gp_saved::save` does,
  so two commands at once cannot both make the list. Lists that already share a
  name (nothing stopped it before v0.4.0) stay: the exact spelling wins, then
  the oldest.
- **Songs keep their order**: the order they were added in.
- **A song is stored once per list by `addto`.** `loadspotify` keeps the
  Spotify list as it is, repeats included.
- **Each saved song has its own row** in `metadata`, starting at 0, so another
  play's start offset is never picked up.
- **During a game, `addto` and `play` are refused** (`GP_BLOCKED_COMMANDS`).
  `addto` names the current song, which is what a round hides.
- **`playlist_limit` applies twice**: `loadspotify` saves at most that many
  songs, `play` queues at most that many, and each says so when it cuts.
- **`play` ends by saying what was queued and what couldn't be found**, as
  `/play` does for a list.
- **A song without a lasting link is refused** by `addto`: `/playfile` uploads
  live on Discord's CDN, whose links expire.
- Without a database every command answers with the usual "no database" error.

## How a saved Spotify song plays

It is stored with its Spotify link, title, artists, album, cover and length,
and queued as `QueryType::Song`, exactly as `/play` queues it. So it is matched
by title, artist and length, not by a bare text search.

The issue asks for the found video to be saved back to the list. That is
already done elsewhere: `track_match` (v0.62.0) keeps each song's video under
its Spotify id, and `/playlist play` reads it through the same lookup. So
nothing is written back, and a second play searches for nothing that was found
in the last 30 days.

## Approaches considered

1. **Uncomment the old module and patch it.** Seven files whose queries have
   the ownership bugs built in, on a queue function that no longer exists.
   More to fix than to write.
2. **New tables for lists and songs.** Cleaner columns, but a migration, a
   rollback that the older bot refuses, and `/aa saved` split from `/playlist`.
3. **Keep the tables, rewrite the storage API and the commands. Chosen.** No
   migration. The storage functions cannot be called without an owner, so the
   ownership bugs cannot come back by accident.

## Not in this change

Sharing lists, saving the whole queue as a list (#205), removing one song from
a list, renaming a list, sources other than Spotify in the load command.
