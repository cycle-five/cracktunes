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
| `/playlist addto <name> [song] [playlist]` | Adds to a list, making it if needed: the song that's playing, or what `song` finds (a search, or a link to a song, album or playlist), or all of another of your lists |
| `/playlist list` | Shows your lists and how many songs each has |
| `/playlist get <name>` | Shows the songs in a list |
| `/playlist remove <name> <song>` | Takes one song out of a list |
| `/playlist play <name>` | Queues a list |
| `/playlist delete <name>` | Deletes a list |
| `/playlist loadspotify <link> <name>` | Saves a Spotify playlist, album or track into a list, making it if needed |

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
- **Adding skips songs the list already has**, and the reply says how many. The
  same song is the same link; without a link, the same title and artist. A song
  saved from Spotify and the same song saved from YouTube count as two. Repeats
  inside what is being added are kept.
- **A search is looked up when it is added**, so the list holds the song that
  was found, and the reply names it.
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

- **`remove` takes one song at a time**, by its number in `/playlist get`, or by
  words from its title or artist, in any order, when they fit only one song. Its suggestions are
  the songs of the list named in the same command. It checks under the lock that
  the song at that place is still the one that was meant, and removes nothing
  otherwise.

## How a saved Spotify song plays

It is stored with its Spotify link, title, artists, album, cover and length,
and queued as `QueryType::Song`, exactly as `/play` queues it. So it is matched
by title, artist and length, not by a bare text search.

The issue asks for the found video to be saved back to the list. That is
already done elsewhere: `track_match` (v0.62.0) keeps each song's video under
its Spotify id, and `/playlist play` reads it through the same lookup. So
nothing is written back, and a second play searches for nothing that was found
in the last 30 days.

A song saved from a link is queued with its saved title and length, so playing
the list looks nothing up for it either.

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

Sharing lists, saving the whole queue as a list (#205), renaming a list.

## Added after the first TuneTitan test (2026-12-29)

The owner made a list with `create`, then `loadspotify` refused to load into
it. They asked to add a playlist to an existing one, and to add a song by
searching for it. `loadspotify` now adds to a list that exists, and `addto`
takes `song` and `playlist`. `remove` came with it: a search can find the wrong
song, and the only way to undo that was to delete the list.
