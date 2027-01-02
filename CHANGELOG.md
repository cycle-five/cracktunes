# Change Log

Each PR adds its entries under `## Unreleased`. The version bump renames that
heading to `## vX.Y.Z (YYYY-MM-DD)` and starts a new, empty `## Unreleased`
above it. When the tag is pushed, cargo-dist copies that version's section into
the GitHub release, so write every line as release notes, and put a Discord
user like `@Jo` in backticks: GitHub turns a bare `@name` into a mention and
notifies whoever owns that login. `scripts/check_changelog.py` (CI, Lint)
checks both.

## Unreleased

## v0.68.4 (2027-01-02)

### Fixed

- `/leave` followed at once by `/play` works. The bot could end up in the channel without
  knowing it, and every `/play` after that failed too.
- Two people can use `/play` at the same moment while the bot is in no call. The bot could
  leave again right after it joined, and the songs stayed silent.

## v0.68.3 (2027-01-02)

### Security

- In an encrypted call, music waits until there is an encryption key. If there was none,
  it used to go out without end-to-end encryption, and nothing said so.
- catacombs 0.3, which signs people in to the dashboard, drops three libraries with known
  flaws: `rsa` 0.9, `crypto-bigint` 0.5 and `libsqlite3-sys` 0.30. None was in use.
  Nobody has to sign in again.

## v0.68.2 (2027-01-02)

### Security

- davey 0.4, which encrypts voice, fixes several security problems, its own and those of
  openmls. A malformed message could crash or stall the bot, and someone in a call could
  stay after being removed or pose as another member.

### Changed

- When someone joins or leaves a call, the bot sends with the new key once Discord says
  that everyone has it, not at once.

## v0.68.1 (2027-01-02)

### Security

- openmls 0.8.3, which encrypts voice, fixes three security bugs. In one, a rejected
  message could block the later ones from the same sender; in another, bad data could
  stop the program.

### Internal

- Seven dependencies updated, reqwest 0.13.6 among them.

## v0.68.0 (2027-01-02)

### Fixed

- Since 2026-11-16 Discord hides the details of channels that CrackTunes cannot view.
  The dashboard no longer offers them as `___hidden___` when you pick a voice channel
  for rooms, and a room is not made in a category whose permissions are hidden.

### Internal

- serenity and poise are at their newest upstream versions. CrackTunes now needs Rust
  1.100, and the Docker image builds with it.
- serenity no longer uses `chrono`, and there is one websocket library in place of two.

## v0.67.1 (2027-01-01)

### Internal

- Two libraries that needed a C compiler are gone: `zstd`, which serenity brought in
  and the bot never used, and `sys-info`, whose only user was a system report that
  nothing called. `ring` and `aws-lc` are the last two.

## v0.67.0 (2027-01-01)

### Fixed

- `/seek` no longer says "The application did not respond" when the song takes more
  than three seconds to move, as going back in a YouTube song can. The seek itself
  did work.

### Internal

- symphonia, which reads audio files and streams, is at 0.6, with songbird's own
  move to it.
- Everything that plays music uses reqwest 0.13, as serenity already did. It was
  held at 0.12 by songbird and rusty_ytdl.
- rusty_ytdl's JavaScript engine, boa, is at 0.22.

## v0.66.1 (2027-01-01)

### Fixed

- SoundCloud songs that come only as AAC play. They used to fail as they started,
  with "only 1 aac frame per adts packet is supported".
- An uploaded MP4 or M4A plays wherever its index is, up to 64 MB. Most programs
  put the index at the end, and those files failed with "missing moov atom".

### Changed

- A copy-protected SoundCloud song is looked up on YouTube by its title, artist and
  length, as a Spotify song is, and the reply says so. When nothing there fits, the
  reply says that the song is protected.
- A Suno link gets an answer that says what to do instead: download the song there
  and upload it with `/playfile`. It can't be played from the link.

## v0.66.0 (2026-12-31)

### Added

- **Your queue follows you.** The songs you ask for are your queue. `/play` with
  no song brings it to the server you're in, and `/play` with a song brings it
  too and adds the song at the end. The song that's playing comes along, when it
  is yours, and picks up where it was, a few seconds early; the server you left
  goes on to its next one. By default that server keeps playing a copy of your
  songs, the one playing included; `queue_sticky = "off"` (`QUEUE_STICKY`) takes
  them with you instead. Uploaded files and paid plays stay where they are.
  `/play` on its own also gets a paused room playing, and with nothing to bring
  it says so without joining. Needs a database.
- **`/myqueue`**: `show`, `new`, `save`, `here`, `switch`, `rename`, `remove` and
  `clear`. You have two queues, and only you see the replies. `save` and `switch`
  say when a copy keeps playing, and `clear` also removes your copy from the
  server you run it in.
- `/auditlog` has four more kinds of change to filter by: Lift (someone's
  waiting songs taken out of the queue), Image (a copy of them left in the
  server), End image (that copy removed) and Put down (songs put into a queue).
- **Connections**, a game for building the queue together. `/connections start`
  begins one: each person in the voice channel gets a turn to queue a song that
  connects to the one before it, in any way they can explain, with
  `/connections add` or the button on each card. It picks up from the last song
  in the queue, if there is one, and the other music commands keep working.
- Whoever takes too long is skipped and the next person is up: 120 seconds, or
  `turn_time` on `/connections start`. `/connections optout` sits you out and
  `/connections optin` brings you back; `/connections kick` (Manage Server)
  removes someone until the next game.
- Everyone else in the voice channel can call a link Solid, worth a point to
  whoever added it, or a Stretch. `/connections show` lists the songs so far,
  and `/connections end` sums the game up with the strongest link and the
  points; the songs stay in the queue. A game also ends when the bot leaves
  voice, and a restart forgets it.

### Changed

- `/clear`, `/stop` and `/leave` still empty the queue, but other people's songs
  are now saved for them; only the queue of whoever ran it is deleted. The reply
  says how many were saved.
- When you've been out of the bot's voice channel for two minutes, your queue is
  saved. A song of yours that's playing finishes; take your queue somewhere
  before it ends and it still comes along. `/clear` does the same. The queue is
  also saved, the song playing included, when the bot is disconnected, leaves by
  itself or a game starts.
- `/play`'s song is now optional.
- **Wrong Prompt** voting opens as soon as the last song ends, and closes when
  everyone has voted or after 45 seconds. There is no countdown before it.
- Wrong Prompt shows song names, while they play, in the vote and in the results,
  instead of "Clip 1", "Clip 2" and so on.
- Wrong Prompt has a new set of 96 prompt pairs, up from 72. They are shorter,
  each one asks plainly for a song, and the two in a pair are opposites.
- **Guess the Statistic** lets you pick yourself, for the usual points, and no
  longer tells you before the answer that a statistic is about you, or isn't.
  The round now waits for everyone's guess, including the person it is about.

### Fixed

- In round-robin mode, `/remove` with a range now removes the songs that
  `/queue` shows at those numbers.

### Internal

- The topology tool reads the symbol names Rust 1.101 writes. It had been naming
  outside code wrongly in its map.
- The build no longer needs a second, older copy of the Opus audio library, or the
  CMake setting it took to compile it.
- The Opus audio codec is now written in Rust instead of C.
- Dependency updates: 18 Rust crates, among them tokio 1.55.1, itertools 0.16 and
  tokio-tungstenite 0.30.

## v0.65.0 (2026-12-28)

### Added

- **Playlists are back**: `/playlist create`, `addto`, `list`, `get`, `play`,
  `remove`, `delete` and `loadspotify`. `addto` saves the song that's playing, a
  search, a link to a song, album or playlist, or all of another of your lists.
  `loadspotify` saves a Spotify playlist, album or track, and `play` queues a
  whole list. `remove` takes one song out, by its number or by words from its
  title or artist. Adding skips songs the list already has. Your lists are private,
  only you see the replies, and they follow you across servers. A link adds,
  and `play` queues, at most 300 songs at a time, unless the bot's owner sets a
  different limit (#753).

### Fixed

- `/aa saved` now says which songs it couldn't find.

## v0.64.1 (2026-12-28)

### Fixed

- After a restart, the song that was playing picks up where it stopped instead
  of starting again. The jump to its old position was sent while the song was
  still loading, and the audio library threw it away. `/seek` just after a song
  starts failed the same way (#727).

## v0.64.0 (2026-12-28)

### Added

- **Guess the Statistic**, a third mode of Aux Anonymous
  (`/aa start mode:Guess the Statistic`). Each round shows a fact from the
  server's queue history, such as who has queued the most songs, whose most
  queued artist it is or who skips the most, and players guess which person in
  the voice channel it is about. There are no songs to send, and music keeps
  playing. It needs at least three people in the channel with queue history on
  the server.
- The mode is **off** on every server until someone with Manage Server runs
  `/aa statistic allow:true`, because its answers show who queued what, which
  the bot otherwise keeps out of channels. `/aa statistic allow:false` turns it
  off again and ends a running game. It needs a database.
- `/aa start` opens a **lobby**: pick the mode with a button, change its
  settings from menus, then press **Start**. Its options still work and fill
  the settings in.
- Wrong Prompt is **opt-in**. Players press **Join** in the lobby, and only they
  get a prompt, so a busy voice channel no longer pulls everyone in.
- `/aa join` joins a game from the lobby or after it has started. In Wrong
  Prompt you come in from the next round.

### Changed

- The party game `/gp` is now **Aux Anonymous**, and its command is `/aa`
  (#718): `/aa start`, `/aa submit` and so on. Its cards, its help and the
  dashboard use the new name, and the mode "Classic GP" is now "Classic".
- `/auxanonymous` is the same command under its full name, so the game can be
  found by name in Discord's command list. `/gp` still works too.
- The command metrics count each name on its own: `aa start`,
  `auxanonymous start` and `gp start` are separate `command` values. A chart or
  alert that filters on `gp` has to include all three.
- A server that limited `/gp` to some roles or channels under Server Settings →
  Integrations has to set the same limits on `/aa` and `/auxanonymous`: Discord
  treats them as new commands.
- A new list of saved songs is a playlist named "Aux Anonymous saved". A list
  you already have keeps its name, "GP saved", and its songs.
- Wrong Prompt gives 180 seconds to send a song by default, like Classic. It
  was 90.
- Sending no song puts you out of the game, and the room is told who is out.
  In Wrong Prompt you get no more prompts until you `/aa join` again. In Classic
  the next rounds don't wait for you until you send a song or run `/aa join`. If
  fewer than four songs come in for Wrong Prompt, the round is replayed once
  before anyone is dropped.

### Fixed

- The how-to-play card of a bare `!aa` was too long for Discord to accept.

## v0.63.0 (2026-12-26)

### Upgrading

- There is one image now. The `vX.Y.Z-coin` tags end with v0.62.0; use `vX.Y.Z`.
  CrackCoin is in every build and stays off, with no `/wallet` command and no
  dashboard switch, until `CRACK_COIN_KEYPAIR` and `CRACK_COIN_MINT` are set.

### Fixed

- `/version` names the commit the bot was built from, and links to it. It said
  "Unknown" in every build.

### Changed

- Dependency updates, among them zstd 0.13.6, which fixes several memory-safety
  advisories. Dependencies nothing used are gone.
- Release builds no longer use link-time optimisation. The binary is about 5%
  smaller, and a release's image is compiled once instead of three times.

## v0.62.0 (2026-12-26)

### Added

- Metrics for each stage of `/play`: how long a link takes to expand
  (`cracktunes_expand_duration_seconds`), each step of a track lookup
  (`cracktunes_lookup_step_duration_seconds`), and the time from an idle
  queue to its next track becoming playable (`cracktunes_first_audio_seconds`).
  Sleevenote requests are labelled by how sleevenote served them (cache,
  direct path, browser or API), and their timings start at 0.1 s.
  See docs/metrics.md.
- A song from a Spotify or Lyra link shows its artist, title, length and cover
  in the queue as soon as it is queued, while the bot is still finding it. Its
  length counts towards the queue's time and the wait for later songs.
- `cracktunes_matched_songs_total` counts the songs the bot found by searching,
  and how many of them were skipped by whoever asked for them within 20 seconds,
  a sign that it was the wrong video.
- The bot remembers which video each song from a link was matched to, so a
  playlist played again needs no searches. A match is looked up again after 30
  days, and forgotten once its video has been found gone twice. It is kept in
  the new `track_match` table, which holds no user or server.
  `cracktunes_match_cache_total` counts how often it helps.
- `cracktunes_match_score` records how well each song from a link fits the video
  the bot picked for it.

### Changed

- A song that YouTube's search can't find is looked for once more through the
  Lavalink node, on YouTube Music and then YouTube, before the bot gives up.
- Songs from Spotify, Lyra and Deezer links are matched to a video by title,
  artist and length, where the bot used to take YouTube's first result. It
  prefers the studio recording to a live version, a cover, karaoke or a music
  video with a long intro, unless that version is what the link names, and it
  never takes a video more than 15% longer or shorter than the song. What you
  type yourself still plays YouTube's first result.
- A long playlist no longer holds up other servers. The bot finds the songs
  that play next first, in the order they will play, shuffled or not, and the
  rest only while nobody is waiting for a song, with at most half of its
  lookups at a time. It searches for at most eight songs a second in all.
- `cracktunes_resolver_wait_seconds` has a `kind` label, so the wait of a
  single `/play` can be told from that of a playlist's later songs.
- The bot no longer runs the same YouTube searches twice over for a song it
  can't find.
- A YouTube link played while nothing else is playing starts a little sooner:
  its stream is got ready while its title is read.
- Autoplay finds its songs the same way `/play` does. A blocked YouTube video
  gets the same second chance through Lavalink, and `/stop` while autoplay is
  still looking for a song no longer lets that song start afterwards.

### Fixed

- `/optplay` with `mode:shuffle` or `mode:reverse` queues a playlist shuffled
  or last song first. Both used to queue it in its own order. A mode the bot
  doesn't know is refused, and `jump`, which never worked, is gone.
- Playing by mentioning the bot no longer takes the first word of a song for a
  mode: "allentown billy joel" was searched for as "billy joel".
- `/playnext` looks a song up exactly as `/play` does. It used to skip the
  first way of finding a song, and the second chance a blocked YouTube link
  gets, so a song `/play` could play might fail with `/playnext`.
- `/playnext` with a YouTube playlist link reads the playlist the way `/play`
  does. It used an older reader that fails on the pages YouTube serves today,
  and then looked every song up again; now the songs go in right after the
  current track at once, in playlist order.
- A Spotify or Lyra playlist longer than the bot's playlist limit (300 by
  default) queues its first 300 songs and says so, as YouTube playlists
  already did. It used to queue every song, so a very long playlist could
  hold up lookups for every server for minutes.

### Internal

- About 1,100 lines of play code that nothing used any more are gone.

### Notes

- To go back to an older version after this one has started, change only the bot
  image and keep the v0.62.0 migrate image. An older migrate image stops on the
  new `track_match` migration, which it doesn't know, and the bot waits for it.
  An older bot runs fine with the new table.

## v0.61.0 (2026-12-22)

### Added

- `/finishlyrics start` plays a short clip of a song in voice and stops before
  the missing words; players guess privately, typed or multiple choice, and
  score each round. Anyone who may use the music commands can stop it with
  `/finishlyrics end`.
- Its song packs are not part of the bot. It loads them, once per run, from the
  folder named by `finish_lyrics_packs_dir` in `cracktunes.toml`, or
  `FINISH_LYRICS_PACKS_DIR`, one `.json` file per pack; with neither set the
  game has no packs. `docs/finish-lyrics/example-pack.json` shows the format
  with a public-domain song.
- While a game runs it owns playback: music commands are refused, and a
  walk-on theme or the idle timeout waits. Its clip plays beside the empty
  queue through `music::voice`, as a walk-on theme does. If the game's task
  dies, playback is given back rather than left refused.

## v0.60.0 (2026-12-21)

### Added

- `/gp start` has a Wrong Prompt mode. Each player privately gets one of two
  paired prompts, everyone's song plays as an anonymous numbered clip, and a
  private ballot picks out who had the other prompt before the round's reveal.
  Choose Random, one theme, or several of 72 pairs in 12 themes. A round with
  too few songs is retried with a fresh pair, and a game in progress survives a
  restart.
- `/gp help` explains both game modes, how each one scores, and the `/gp`
  commands. Only you see the reply.

## v0.59.0 (2026-12-21)

### Added

- GP has a 💾 Save button next to Like. It keeps the song playing now in your
  own private list, without changing votes or scores; saving the same song
  again does nothing. `/gp saved` queues your saved songs in full, outside a
  game. The list is a playlist named "GP saved" (or "GP saved 2" and so on, if
  you already have a playlist by that name).

## v0.58.1 (2026-12-21)

### Fixed

- `/play` with a playlist link from YouTube Music (`music.youtube.com`), the
  mobile site or `youtube.com` without `www` now loads it as a playlist.
  Before, the whole list was read as one track, which took over a minute and
  failed with "Couldn't load audio from that link or search!" when any video
  in it had been removed.

### Removed

- `/playytplaylist` is switched off. It never queued anything, and replied
  with an "Invalid Form Body" error. Give the playlist link to `/play`.

## v0.58.0 (2026-12-20)

### Changed

- One queue message per server. `/queue` again moves it to the bottom of the
  chat and removes the old one. It no longer expires after an hour, its
  buttons keep working after a restart, and it is redrawn at most once at a
  time, so it keeps up while several playlists load.
- A server's saved volume is now applied each time a track ends, in every
  server. Before, it was only applied where `/queue` had been run.

### Notes

- Queue messages posted before this release have buttons that no longer
  respond; run `/queue` once to get a new one.
- After the bot restarts, the queue message stops updating until someone
  presses one of its buttons or runs `/queue`.

## v0.57.1 (2026-12-20)

### Fixed

- A playlist queued to play next (`/playnext`, or `/play` with `mode:next`)
  was filed under "Autoplay" instead of the person who asked, so it took
  Autoplay's turns in round robin; and it looked every track up at once
  instead of a few at a time like other playlists. It now loads like any other
  playlist: its places appear in the queue at once, in front of the
  requester's own tracks, the reply comes straight away and names any tracks
  that could not be found, and a track YouTube blocks is retried through the
  Lavalink node.

## v0.57.0 (2026-12-20)

### Added

- A collapsed queue message. Instead of every upcoming track, ten to a page,
  it shows what is playing (and who asked for it), the next track, the turn
  order (one line per person with tracks left: their next track, and where it
  sits among their own), and a bottom line with the current track's place in
  the queue, the total length and the time remaining. While a track is still
  loading the times are marked "at least".
- A button on the queue message flips that one message between the two forms:
  "Collapse" on the full view (beside the paging buttons), "Expand" on the
  collapsed one, which returns to the page it was on. The button changes only
  that message, never the server's setting, and the redraw as tracks end or a
  playlist loads keeps each message in the form it was left in.
- `/queueview` sets, per server, which form a new queue message starts in:
  `full` (every upcoming track, ten to a page) or `collapsed` (the summary), or
  `default`, which clears the server's setting so it follows the bot default.
  With no argument it reports the current form. `QUEUE_VIEW` sets the bot-wide
  default for servers that have not chosen: `full` or `collapsed`; unset or
  anything else means `full`. Changing the setting does not change queue
  messages already posted.

### Fixed

- The paging buttons on a queue message worked out the number of pages once,
  when `/queue` ran, so after the queue grew or shrank they could page to a
  page that no longer existed. They now use the queue as it is when pressed.

### Notes

- One migration adds a nullable `queue_view` column to `guild_settings`. Run
  the migrate image before the bot starts. An older release runs against the
  migrated table unchanged.

## v0.56.3 (2026-12-20)

### Fixed

- A playlist queued into an empty queue (after a restart, or after the bot
  left the voice channel) played in plain queue order even on a server set to
  round robin, until someone queued a single track. The playlist load now
  applies the server's play mode itself. Present since v0.55.0.

## v0.56.2 (2026-12-20)

### Fixed

- A big playlist loaded far slower than a small one: a 166-track playlist took
  over four minutes where a 50-track one took ten seconds. While a playlist
  loads, the queue message is redrawn every few seconds, and the loader waited
  for each redraw to finish before going back to finding tracks; on a busy
  channel Discord can take several seconds over one. The redraw now runs
  alongside the lookups. A redraw that takes a second or more is logged.

## v0.56.1 (2026-12-20)

### Fixed

- A `/play` whose text contained a line break, a `"` or a `\` (for example a
  title pasted together with a link on the next line) crashed the search: the
  reply stayed on "loading…" for good, and autocomplete crashed on every
  keystroke while it was typed. Such characters are now turned into spaces
  before the text is searched for.
- If a lookup crashes for any other reason, `/play` now answers with an error
  and gives its place in the queue up, where it would leave the reply on
  "loading…".

## v0.56.0 (2026-12-19)

### Changed

- Finding the tracks for `/play` now shares one limit across the whole bot
  (`resolve_concurrency`, default 4; it used to apply to each playlist on its
  own), and servers and people take turns, so one big playlist cannot take
  every turn.
- A playlist's tracks fill in as each is found. The playlist still plays in
  its own order, so a track that is slow to find holds the tracks after it from
  playing until it is found or given up (60 seconds at most). If the playlist
  has been shuffled, or a track has been moved into or out of it, whatever is
  ready plays.
- A single `/play` now also waits for a free turn, and gives up after 60
  seconds with "The lookup timed out".
- The play history rows of a playlist, and the names after "Couldn't find:",
  follow the order the lookups finished, not the playlist's order.
- `/stop` and `/leave`, and the bot leaving on its own (idle timeout, being
  kicked), end a load at once.
- Four new metrics describe the lookup line; see `docs/metrics.md`.
- A playlist added with `mode:next`, a playlist's listing, autoplay and the
  guessing game are unchanged.

## v0.55.3 (2026-12-19)

### Changed

- Dependency updates only: 120 minor and patch updates to Rust crates (#714),
  `cookie` 0.18.4 (#684), and a CI action (#664). No change in behaviour is
  intended.

## v0.55.2 (2026-12-19)

### Changed

- Two small behaviour changes. A `/play` of a list in which the Lavalink node
  rescued several tracks says so once, where it would say it once per track.
  And a link that is found but cannot be played is no longer written to the
  play history; it still fails with the same message. Internally, the lookups for a single track and for a list added to the
  end of the queue now go through one backend interface that knows nothing of
  Discord. A list added with `mode:next` and the playlist listing fetch itself
  still use the old path.

## v0.55.1 (2026-12-19)

### Fixed

- Release tooling only: v0.55.0 has images but no GitHub release, because the
  host cargo-dist's installer downloads from began refusing requests. The
  installer now takes the same file from cargo-dist's GitHub release. The bot
  is the same as v0.55.0.

## v0.55.0 (2026-12-19)

### Changed

- `/play` of a Spotify or Deezer listing or a playlist now puts every track in
  the queue at once, marked as loading, and says "Queued N tracks." once. The
  places fill in list order as their lookups land, and playback starts from
  the first track that is found. Before, the first track went in alone, then batches
  of 24, with a counter on the reply.
- Tracks that cannot be found are named in the reply ("Queued 25 of 27 tracks.
  Couldn't find: A, B") instead of vanishing. A list where none is found is an
  error, and a paid play of it is refunded. A lookup that takes longer than a
  minute is treated as not found.
- `resolve_concurrency` in `cracktunes.toml`, or `RESOLVE_CONCURRENCY` in the
  environment, sets how many lookups one list keeps in flight. The default is 4
  (it was a fixed 8); values below 1 become 1 and above 16 become 16.

## v0.54.2 (2026-12-19)

### Fixed

- `/play` of a playlist or album now says "Queued N tracks" as soon as its
  first track is in, and keeps a count of the rest as they load. Before, the
  reply stayed on "Searching…" until the first 24 tracks had loaded, which
  could take a quarter of a minute.

## v0.54.1 (2026-12-19)

### Fixed

- The queue now says "Finished" (or autoplay continues) when the last track is
  skipped while a `/play` is still loading and that load then fails. A
  cancelled `/play` can no longer make a later failed `/play` announce
  "Finished" on an idle server.
- Autopause now holds a track that was still loading when the previous one
  ended: it starts paused once it has loaded, instead of playing on. `/pause`
  while the next track is still loading now does the same.
- Skipping the last two tracks in quick succession no longer posts "Finished"
  (or starts autoplay) twice.
- `/skip` no longer says it skipped everything while a track is still loading.
- The dashboard queue marks a loading track as "loading…", with no link or
  length, until it has loaded.

## v0.54.0 (2026-12-19)

### Added

- `/play` now reserves a place in the queue and replies at once, before the
  link or search has resolved. Until it does, the entry shows as "loading…"
  in the queue. If the lookup fails, the entry is removed and the reply says
  so. If someone removes the track while it is still loading, that is
  reported as removed.
- A round-robin play mode. `/playmode` sets it per server: `linear` (the
  default, tracks play in the order queued, as before) or `round_robin` (one
  lane per person, and turns rotate between them), or `default`, which clears
  the server's setting so it follows the bot default. `QUEUE_PLAY_MODE` sets the
  bot-wide default for servers that have not chosen: `linear` or
  `round_robin`; unset or anything else means `linear`. The `/gp` game always
  plays linear.
- The queue is now organised in blocks. Every `/play` creates a block, and a
  block remembers the tracks it has played (up to 200 per server). There is no
  "previous" or block command yet.
- The `reserve` action in the audit log, for a `/play` that took its place.

### Changed

- A playlist stays one block while it loads, so its tracks stay together.
- A track moved within the queue joins the block it lands in.
- Shuffling in round-robin mode stays within blocks.
- `/skip` and vote-skip, while the only thing at the front of the queue is
  still loading, answer "nothing playing" and leave the loading entry.
- The saved queue keeps its blocks, and is saved in play order.

### Notes

- One migration adds a nullable `play_mode` column to `guild_settings`. Run the
  migrate image before the bot starts.
- Rolling back to v0.53.2 is safe for the new settings column and for saved
  queues. v0.53.2 cannot read `reserve` audit rows, so `/auditlog` and the
  dashboard history fail until they are removed. Run
  `DELETE FROM queue_audit WHERE action = 'reserve';` after rolling back.
  From this version on, an audit row with an action the bot does not know
  shows as "did something this version does not know" instead of failing the
  page.

## v0.53.2 (2026-12-18)

### Added

- When the Lavalink node takes a link YouTube refused the bot, the user is
  told so, and asked to consider donating a throwaway Google account to the
  pool. `LAVALINK_DONATE_URL` adds a link to the message; unset leaves it
  out.

## v0.53.1 (2026-12-18)

### Fixed

- A fresh `/play` of an age-gated YouTube link never reached the Lavalink
  node. Both resolvers failed on it, so the command returned the error and
  nothing was queued for the fallback to retry; the fallback only ever
  fired for a track restored from a saved queue. When a single YouTube video
  link cannot be resolved and a Lavalink node is connected (and
  `LAVALINK_ROUTE` is not `off`), the node is now asked to load it, and the
  track is queued from what the node reports (title, author, length,
  thumbnail) and starts on Lavalink directly, with no songbird attempt first.
  It is one queue entry like any other, and the next track goes back to
  songbird. If the node is not configured, not connected, or cannot load the
  link either, the original error is shown as before. Searches, playlists
  and other sources are unchanged.

## v0.53.0 (2026-12-17)

### Added

- Lavalink as a fallback player beside songbird, chosen per track (#398).
  Set `LAVALINK_HOST` (and `LAVALINK_PASSWORD`, `LAVALINK_PORT`,
  `LAVALINK_SECURE`) to use a Lavalink v4 node. songbird still plays every
  track; a track songbird cannot start (an age or login gate, or any other
  failure before it plays) is played again on Lavalink, once, and the next
  track is songbird's again. A track never moves mid-play. `LAVALINK_ROUTE`
  can be `all` (everything on Lavalink, for testing the node) or `off`.
  Without `LAVALINK_HOST` nothing changes.

### Changed

- A walk-on theme bought while a fallback track plays on Lavalink is
  refunded as unplayable: themes are mixed by songbird, which is not connected then.

## v0.52.3 (2026-12-15)

### Fixed

- Some YouTube tracks failed to start with "403 Forbidden", one after another.
  The image carried yt-dlp 2026.10.26, which can no longer solve the JavaScript
  challenges in YouTube's current player, so every lookup warned "n challenge
  solving failed" and could hand back stream addresses YouTube then refused.
  The image now ships yt-dlp 2026.12.12, which solves them again.
- The image build had kept reusing that old yt-dlp: it downloaded "latest", and
  the build cache replayed the first download into every later image. yt-dlp is
  now pinned to a version and checked against its published SHA-256, so each
  update is a deliberate bump that the cache cannot skip.

## v0.52.2 (2026-12-12)

### Fixed

- `/summonchannel` had nowhere to say which channel. Its two options were never
  registered with Discord, so every run arrived with no channel, and the bot
  answered "We are not in the same voice channel!" unless you were already in
  one. The command now shows a voice channel picker and a channel id option.
- `/summonchannel` with neither option filled now asks which channel, instead of
  falling back to the one you are in. `/summon` still comes to you.

## v0.52.1 (2026-12-10)

### Fixed

- The prefix form of `playnext` with nothing after it searched for the word
  "next" and played the first result. So did `optplay` with a mode and no song.
  Both now answer as any play command with no song does.

### Changed

- `/playnext` requires its song or link. It was optional only while the command
  also took a file, which it stopped doing in v0.3.2. An empty `/playnext` used
  to resume a paused song; `/resume` does that.

## v0.52.0 (2026-12-10)

### Changed

- Nothing a user can see changes. The voice connection now has one owner,
  `music::voice`, the only code that may name songbird's `Call` or its
  manager. Clippy enforces it: a `Call` named anywhere else fails the lint.
- Why: on 2026-12-10 production, then on v0.48.0, stopped hearing Discord for
  about two hours. A command held the call lock across a wait that never
  returned, and serenity's gateway loop takes the same lock. Commands, handlers
  and the add path no longer hold or pass a `Call`, so nothing of ours can keep
  that lock.
- The queue operations (`pause`, `skip`, `stop` and the rest in `music::ops`),
  the queue lease and the status message no longer take a call. The lease
  records the voice channel itself.

## v0.51.2 (2026-12-09)

### Fixed

- A playlist's "Queuing playlist… n/total" line now counts up in servers that
  keep replies private. It was edited as a channel message, which Discord
  refuses for a private reply, so the line sat unchanged until the whole list
  was in.

## v0.51.1 (2026-12-09)

### Fixed

- `/register` no longer hangs when its button is pressed quickly. The slash
  form could miss the press and then wait for good, while Discord showed
  "didn't respond in time". It now listens before it shows the buttons,
  answers the press itself, and gives up after two minutes with a message.

### Changed

- The next song starts loading ten seconds before the current one ends,
  up from five. Five was sometimes too short for a YouTube track, which left
  a moment of silence between songs.

## v0.51.0 (2026-12-08)

### Internal
- The bot keeps each server's queue itself and gives songbird one track at a
  time, with the next one prepared. songbird's own queue is no longer used.
  Second step toward #398; no change in behaviour is intended.
- A track removed from the queue before it played no longer counts as an
  ended track in the metrics.

## v0.50.0 (2026-12-08)

### Fixed

- `/addto` works again: it read the current track's details from a place
  nothing filled, so it always answered "Failed to get metadata".

### Internal

- The queue's readers and track-end handling no longer use
  songbird's track types directly. First step toward a queue the bot owns
  (#398). No change in behaviour.

## v0.49.0 (2026-12-01)

### Added

- **Lyra Music links.** `/play` and `/gp submit` now understand
  `listen.lyramusic.app` links. A track link plays the song. An album or
  playlist link plays when its address names where the music came from
  (Deezer or Spotify). A shared Lyra playlist can't be read, because Lyra
  doesn't publish its songs; the bot says so and suggests pasting the original
  Spotify link instead.

### Fixed

- A `cdn.discordapp.com` link typed into `/play` without attaching the file no
  longer crashes the command; it is tried as an ordinary link.
- `/gp submit` searches for text that starts with `http://` or `https://` but
  is not a usable link (for example a link with spaces in it), instead of
  failing on it.

### Changed

- Internal: every command that takes a song now decides what it was given in
  one place (`crack-music`'s `intake` module), so a new link source is added
  once instead of once per command.

## v0.48.0 (2026-11-25)

### Added

- **Prometheus metrics.** The bot can now serve its own counters, gauges and
  histograms at `GET /metrics`: commands and their timings, track resolves,
  failures, starts and ends, per-server playback time, gateway state (whether
  a gateway event arrived lately, and when the last one did), the
  residential-proxy, search and sleevenote fallbacks, and process stats. It is
  off unless `METRICS_BIND` is set (for example `0.0.0.0:9091`); with it unset
  nothing listens. The endpoint has no login, so keep it on a private network
  and never route it through a public proxy. The old `crack-metrics` build
  feature is gone: metrics are always compiled in. Every metric is listed in
  `docs/metrics.md`.

### Changed

- **The per-command "crack-metrics feature not enabled!" warning is gone from
  the logs.**

## v0.47.1 (2026-11-25)

### Fixed

- **A song picked from `/play`'s suggestions no longer fails with "no
  results".** Discord sometimes sends the bot a suggestion's label, such as
  "Tyler Cassidy - Chris Watts (02:53)", in place of the link behind it, and
  a YouTube search for a title with its length on the end finds nothing. The
  bot now remembers which link each recent suggestion stood for and plays
  that exact video when the label comes back. A label it no longer remembers
  is searched for without the trailing length.

## v0.47.0 (2026-11-24)

### Added

- **Residential-proxy fallback for age/login-gated YouTube.** A video that
  YouTube refuses to a datacenter IP ("Sign in to confirm you're not a bot")
  is retried through a paid residential proxy, carrying both the metadata
  resolve and the audio stream through one sticky residential exit IP so the
  IP-bound stream URL still fetches. Normal tracks are unaffected and never
  touch the proxy. The feature is inert unless `PROXY_FALLBACK_HOST`,
  `PROXY_FALLBACK_USER` and `PROXY_FALLBACK_PASSWORD` are set (see
  `docs/residential-proxy-fallback.md`); when a proxy exit IP is itself
  flagged by YouTube, it retries fresh exits (up to five) until one clears.
  Spend is bounded by the provider's prepaid balance — there is no in-bot
  metering.

## v0.46.5 (2026-11-21)

### Fixed

- **`/gp submit` answers when the search is slow.** When the first search
  found nothing, the bot asked yt-dlp, which takes four or five seconds.
  Discord drops a command left unanswered for three, so the player saw "The
  application did not respond" and never learned whether the song was found.
  `/gp submit` now tells Discord the answer is coming once a search has run
  for a second and a half. A song found quickly is still confirmed at once.

## v0.46.4 (2026-11-17)

### Fixed

- **`/lyrics` finds lyrics again.** It searched Genius, which now answers
  scripted clients with a 403 human check, so lookups failed. It now uses
  `lyric_finder` 0.3.0, which searches LRCLIB, an open lyrics database that
  needs no API key. One lyrics client is shared by the whole bot, so when
  LRCLIB rate-limits it, every server waits out the `Retry-After` instead of
  asking again.

### Internal

- **`lyric_finder` comes from crates.io.** It was the copy inside the
  spotify-player fork, taken from git; it is now the published crate.
  `markup5ever_rcdom` and `xml5ever` leave the dependency tree with the Genius
  HTML scraper.
- **Lint passes on Rust 1.100.** The new stable changed two lints, and CI
  follows stable, so every pull request failed Lint. Clippy's
  `disallowed_types` no longer fires on a `use`, which left one `#[expect]` in
  the voice rooms code with nothing to expect; it is removed. And
  `unreachable_code` now reports an `Err` arm that can never run, which
  `poise::command` generates for a prefix command's free-text argument; the six
  files with such commands expect it. Nothing the bot does changes. Building
  on Rust 1.99 or older now fails clippy in those places: run
  `rustup update stable`.

## v0.46.3 (2026-10-31)

### Changed

- **Dependency updates only; no CrackTunes code changed.** 7 crates take
  patch or minor updates: `aws-lc-rs` 1.19.0 and `aws-lc-sys` 0.47.0 (the
  TLS crypto library), `rustix` 1.1.6, `ctutils` 0.4.7, `openssl-probe` 0.2.2,
  `realfft` 3.5.1 and `unicode-width` 0.2.3.

### Internal

- **CI stops building things it throws away.**
  - The "nightly" Build and Lint legs had run stable since 2026-08-22, because
    `rust-toolchain.toml` outranks `rustup default`. Each was a second copy of
    its stable leg, so both are gone.
  - The fmt check now really runs nightly rustfmt (`cargo +nightly fmt`), so
    `rustfmt.toml`'s nightly-only options are enforced again. They had been
    ignored with a warning since August. Master already passes them.
  - Build no longer runs `cargo sqlx prepare`, whose output nothing read, or
    master's `cargo build --release`, whose binary was never uploaded.
  - Master no longer rebuilds the whole test suite in release mode for a tree
    its PR already tested. It runs the same debug suite as a PR, which still
    gates the image and leaves a cache new PRs can start from.

  Nothing the bot does changed.

## v0.46.2 (2026-10-31)

### Changed

- **No test reaches the network any more.** Seven tests called YouTube or
  top.gg on every run and passed whether or not the call worked, so they
  checked nothing about CrackTunes. They are gone, along with 16 opt-in tests
  that only asked whether YouTube was up and still answering the way it used to.
- **Faster tests.** Five tests waited out real timeouts or a fixed sleep; they
  now take milliseconds. `docs/testing.md` now starts the test database in
  memory, which runs crack-economy's suite in about 3 s rather than 17 s.
- **The play history writer is named for what it is.** One background task
  records each queued track for play history; it was called a worker pool.
  Behaviour is unchanged, and an unused path that wrote play history directly
  is removed.

## v0.46.1 (2026-10-31)

### Changed

- **Dependency updates only; no CrackTunes code changed.** 21 crates take
  patch or minor updates, among them `uuid` 1.29.0, `cc` 1.10.0, the `icu_*`
  family 2.4.0, `webpki-roots` 1.0.11, `smallvec` 1.16.4 and `trim-in-place`
  0.1.8. The test-only `crack-test-macros` moves to `syn` 3, which other
  crates already brought into the build.

## v0.46.0 (2026-10-28)

### Upgrading to v0.46.0

- **Economy lines stop going to the mod log.** Pick a public channel as the
  **Economy log** on the dashboard (Settings, Economy) to get them back, and
  point the mod log at a moderators-only channel. Nothing is posted to an
  economy log until you set one.

### Added

- **An economy log.** A new per-server setting, **Economy log**, beside the
  announcement channel on the dashboard. It is public by design: it carries
  who used what on whom, crowdfunds, pranks ended early and unmaskings, as
  plain lines that never ping, and it never names an unsigned buyer, crowdfund
  starter or backer. A crowdfund names each person only if their own pledge was
  signed; the rest are counted. Moderators' actions appear as "a moderator".
  It is off until a channel is set, needs View Channel and Send Messages there,
  and `/economy status` shows it.
- **`/economy reveal <member> [action]`.** A moderator unmasks an unsigned
  prank for free. CrackTunes posts
  `A moderator unmasked the rename on @Jo: @Mika` as a plain message in the
  channel (not as a reply to the command, which Discord would label with the
  moderator's name), tells the moderator privately, and logs it to both logs.
  The effects are those of a bought reveal.
- **The mod log records what the shop did to a member**, with no buyer:
  `CrackTunes server-muted @Jo (shop: Mute)`, and the same for unmute, deafen,
  undeafen, moves and nickname changes. Moderators' economy actions (immunity,
  credit adjustments, `/economy cancel`, `/economy reveal`) go to both logs,
  naming the moderator in the mod log and saying "a moderator" in the economy
  log. An adjustment's reason is shown in both logs, so the public economy log
  too; a grant's reason is shown only in the mod log.
- **Mute Members is an optional room permission**, shown by `/rooms status`
  and the dashboard.

### Changed

- **The mod log no longer carries the economy's story.** Shop purchases,
  cleanses and crowdfund lines moved to the economy log, and the mod log never
  names a buyer, a crowdfund's starter or a backer. Every log line is now
  written as if the whole server reads it.
- **A room's Mute now server-mutes the member while they are in the room**, so
  it works mid-sentence; before, it only denied Speak, which Discord applies
  when someone next joins. Moving elsewhere (the hub included) unmutes at once;
  after a disconnect the unmute is owed until their next voice join in the
  server (or the bot's startup check); rejoining the room mutes again. A
  moderator's server-unmute in the room wins until they rejoin, someone already
  server-muted by a moderator or the shop is never taken over, and the Unmute
  button lifts the room's Speak deny and the room's own server mute (never
  someone else's). Without Mute Members the room falls back to the Speak deny
  and says so. The room's own mute is not logged twice. Known edge: if the room
  mutes someone the shop had already muted, they can speak in the room after
  the shop's mute ends, until they rejoin.

### Fixed

- **An unsigned prank card could name its buyer.** When a card couldn't be
  posted where it goes, it fell back to a reply to the buyer's command, which
  Discord labels "<buyer> used /shop ...". An unsigned card is now skipped and
  the buyer is told privately; a signed card keeps the fallback.

## v0.45.3 (2026-10-27)

### Fixed

- **A track is looked up once, not twice.** Playing a link or a search ran
  yt-dlp for the track's title and then again to open its stream, because
  songbird's `YoutubeDl` kept only the metadata. The CycleFive fork now keeps
  the first result and opens the stream from it, if it is under 30 minutes
  old, so a track starts one yt-dlp run sooner, and part of YouTube's wait
  (below) has already passed. A retry after a refusal still asks yt-dlp
  afresh.
- **YouTube's wait is a pre-roll ad, and long ones are waited out.** The ~5 s
  hold behind the 2026-10-27 failures is the ad YouTube served with the
  stream: yt-dlp's `available_at` is when that ad would have ended (a
  skippable ad's skip point, or an unskippable ad's whole length), and no ad
  means no wait. Two unskippable ads can run 30 to 40 s, past the old 30 s
  cap, so the cap is now 45 s.

## v0.45.2 (2026-10-27)

### Fixed

- **YouTube tracks play again.** YouTube now refuses a freshly resolved stream
  URL with `403 Forbidden` for its first ~5 seconds, and yt-dlp reports when it
  opens (`available_at`). songbird fetched at once, so every YouTube track
  failed to open, and the retry only re-resolved into a new wait. songbird now
  comes from the CycleFive fork, which waits until `available_at` (at most
  30 s) before fetching: a track starts about 5 s later, as yt-dlp's own
  downloads do.

## v0.45.1 (2026-10-26)

### Internal

- **Clippy is the gate for imports in non-test code, and lints the tests for
  everything else.**
  - One `[workspace.lints]` table in the root `Cargo.toml`, which every crate
    inherits, so a local `cargo clippy` is the same check CI runs.
  - It denies `clippy::all`, `wildcard_imports` and `enum_glob_use`, and
    rustc's `ambiguous_glob_reexports` and `hidden_glob_reexports`. It also
    warns on rustc's `unnameable_types` (an error under `-D warnings`), so a
    `pub` type a caller can't name fails CI instead of going unnoticed.
  - CI's clippy now covers test code (`--all-targets`) for every lint except
    the two import lints: those skip test crates and `#[cfg(test)]` code, so
    they gate non-test code only. Review keeps globs out of tests and out of
    `pub use`. The hits that turned up are fixed.
  - Every `pub use x::*` re-export, 127 of them, became an explicit list of
    what callers use, plus what `unnameable_types` asks for. clippy can't flag
    a glob re-export, so review keeps new ones out. During the split, a glob
    had hidden a function's real dependency from grep.
  - The unregistered `saychan`, `saychanid` and `smoketest` commands, which
    only a glob kept public, are marked `#[expect(dead_code)]`.

  Nothing the bot does changed.

## v0.45.0 (2026-10-26)

### Internal

- **Step 4c: the /gp game is its own crate, `crack-gp`.**
  - What moved: the game's state machine, its cards, its prompt deck, its saved
    form and writer, and its table. The game's methods live on a `GpData`
    handle, and `Data` delegates to it.
  - What stays in crack-core: the poise commands, the card delivery and boot
    resume.
  - crack-gp depends on crack-music for the lease a game claims.
  - `cargo test -p crack-gp` builds no crack-core.

  Nothing the bot does changed.

## v0.44.0 (2026-10-26)

### Internal

- **Step 4b-2: the music player is its own crate, `crack-music`.**
  - What moved: the player (ops, the queue's primitives, the lease, autoplay's
    buffer, audit, search, the dashboard controls), its sources and its tables.
  - What stays in crack-core: the glue built on poise or the status message,
    meaning the `/play` query modes, the logged queue entry points, resume and
    the `Surface` implementation.
  - crack-core re-exports the old paths.
  - `cargo test -p crack-music` builds no crack-core.

  Nothing the bot does changed.

## v0.43.0 (2026-10-26)

### Internal

- **Step 4b-1: the music player's seams.** Still inside crack-core:
  - The code that will move to `crack-music` stops naming `Data`, poise's
    `Context` and crack-core's Discord layer.
  - It takes a `MusicData` handle instead. `Data` delegates the lease and
    autoplay methods to it.
  - Settling an op (refreshing the queue and now-playing messages) and the
    dashboard's echoes go through a small `Surface` trait that crack-core
    implements.
  - poise's constructors and the `/play` query modes are crack-core extension
    traits.
  - `queue.rs`'s logged entry points live in their own file.
  - crack-testing drops a poise dependency it never used.

  Nothing the bot does changed.

## v0.42.0 (2026-10-26)

### Internal

- **Step 4a: guild settings are their own crate, `crack-guild`.** Guild
  settings, permissions, the plan, the per-guild session cache and their
  queries left crack-core. The settings trait is implemented for a `GuildData`
  handle (the pool, the settings map and the bot's prefix), and `Data` keeps it
  by delegating, so no caller changed. Autoplay's session switch, which is
  music state, stays with the music code. crack-core re-exports the old paths.
  `cargo test -p crack-guild` builds no crack-core. Nothing the bot does
  changed. Step 4 is now three parts: guild settings, then the player, then
  `/gp`.

## v0.41.0 (2026-10-26)

### Internal

- **Step 3 of 4: voice rooms and the mod log are their own crate,
  `crack-rooms`.** The rooms, the mod log and their queries left crack-core;
  their functions take a `RoomsData` handle (the pool and the two registries)
  instead of `Data`. The delivery layer they send through (the transport,
  button presses, the courier's sends, the throttle and the Discord
  conversions) moved down to crack-common, with poise's reply builders left in
  crack-core as `ToPoiseReply`. crack-core re-exports the old paths.
  `cargo test -p crack-rooms` builds no crack-core. Nothing the bot does
  changed.

## v0.40.0 (2026-10-26)

### Internal

- **Step 2 of 4: the economy is its own crate, `crack-economy`.** The economy,
  CrackCoin's glue and their queries left crack-core; its functions take an
  `EconomyData` handle (the pool and the economy's registry) instead of `Data`.
  crack-core keeps the Discord glue (shop buttons, walk-on theme playback,
  target facts) and re-exports the old paths. `cargo test -p crack-economy`
  builds no crack-core. The template-database test runner is its own crate,
  `crack-test-db`. Nothing the bot does changed; `/coinflip`'s choices are
  pinned.

## v0.39.0 (2026-10-26)

### Internal

- **crack-core is splitting into crates (step 1 of 4).** `CrackedError`, the
  user-facing strings, `CrackedMessage` and its neutral rendering moved to a new
  crate, `crack-common`, which depends on neither poise nor crack-core; crack-core
  re-exports them at their old paths. Feature messages (`/gp`, voice rooms, the
  mod log) render through a `Payload` trait, and `/gp start`'s notice is a
  `GpCard`. What the bot sends is unchanged. Design:
  `docs/superpowers/specs/2026-10-25-split-crack-core-design.md`.

## v0.38.0 (2026-10-25)

### Internal

- **Messages are platform-neutral.** `CrackedMessage` and every card it carries
  hold refs and plain text, and rendering produces `crack_model::Card`/`Row`
  instead of serenity builders. `messaging::discord` is the one place that turns
  them into Discord messages, and clippy keeps it that way. What the bot sends
  is unchanged.

## v0.37.0 (2026-10-25)

### Internal

- **`crack-model`**, a new crate with no platform dependency, holds
  platform-neutral refs (`UserRef`, `CommunityRef`, `RoomRef`, `RoleRef`,
  `MessageRef`), and `crack_types::discord` converts them to and from serenity
  ids. CI checks that `crack-model` stays free of platform crates.
- **Server settings hold refs** instead of serenity ids or bare numbers.
  Storage and every serialised form are unchanged. The never-loaded
  `authorized_users`/`authorized_groups` settings and the unregistered
  `/authorize` and `/deauthorize` commands are gone; their tables stay until
  v0.36.2 is out of the rollback window.
- **The dashboard backend speaks refs.** A dashboard URL with the guild id
  `18446744073709551615` now answers 404 instead of panicking.

## v0.36.2 (2026-10-23)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.36.2: dependency batch (#629, #625) and ctutils 0.4.5 (#630)
- Test tooling, part 2: the mutants check (#628)

## v0.36.1 (2026-10-22)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.36.1: TLS-stack and tokio security updates (#627)
- Test tooling, part 1: nextest, llvm-cov, template test DBs, cargo-mutants tooling (#624)
- docs: investigation — CrackTunes on Matrix (not now; keep the seam) (#623)

## v0.36.0 (2026-10-22)

### Added

- **v0.36.0, voice earning can require a camera.** For servers where "cam up"
  is the culture, the dashboard's economy settings have a new switch, "Voice
  earning requires camera", off by default. With it on, a member earns voice
  credits for a minute only while their camera is on; a screen share alone
  doesn't count, and the person keeping them company doesn't need a camera.
  The other voice rules still apply, and message credits are unchanged.
  `/economy status` shows "per voice minute with camera on", and `/credits
  history` tells members the rule under their totals. A stored setting from
  before this release reads as off. **Rolling back below v0.36.0** is
  image-only: the switch is kept but ignored, so cams-off members earn again.

## v0.35.0 (2026-10-22)

### Added

- **v0.35.0, CrackCoin: credits into a worthless devnet token.** In the new
  `-coin` image (the plain image is unchanged), members link a Solana address
  with `/wallet link` and turn credits into CrackCoin with `/wallet withdraw`,
  1 credit for 1 coin, on Solana's devnet test network only. CrackCoin refuses
  to run against mainnet. Admins turn it on per server with "CrackCoin
  withdrawals" on the economy dashboard page (the economy must be on too). A
  member has one withdrawal in flight at a time, and every `/wallet` reply is
  private: an address is shown only to its owner and nothing announces a
  withdrawal. A withdrawal either mints or is refunded, never both and never
  neither. Credits are refunded for one of four reasons: it was never sent, it
  failed on chain, it expired (the chain proves the transaction can never
  land), or devnet was reset. An unreachable chain only delays the outcome: the
  credits stay held until the chain proves one. If this were wrong, a member
  could lose credits or get coins twice, which is why a refund needs proof.
  Without its settings the image starts with CrackCoin off and says why; music never
  depends on devnet. **Rolling back below v0.35.0:** the bot image may go back,
  but the migrate image STAYS at v0.35.0 (the v0.34.0 migrate image stops with
  `VersionMissing` on a migration it doesn't know). A lean build can't settle
  a withdrawal, so this must return 0 first:
  `SELECT count(*) FROM coin_withdrawals WHERE state = 'pending'`. Coins
  already minted stay minted. See `docs/crack-coin.md`.

## v0.34.0 (2026-10-21)

### Added

- **v0.34.0, the economy, part 3: music and group play.** Credits now buy
  things for the whole room. `/shop theme` plays up to 10 seconds of a song
  (from a start you choose) when a member next joins voice within a week, mixed
  over the music or, if CrackTunes is idle, by joining briefly; `/shop dedicate`
  queues a song "for" someone and `/shop jump` queues one to play next, both
  under the music channel rule and never during a `/gp` game. A paid play takes
  one song (a playlist link is refused before the charge), and its card always
  names the buyer, as `/play`'s reply and now playing already do.
  `/bounty place` puts a stake on a member's head for 7 days, and whoever next
  lands a prank on them collects every bounty on them but their own;
  `/crowdfund start | pledge | list` lets members pool credits for a prank
  (rename, clown, lock, mute, deafen or jail) against someone, which runs when
  the goal, the prank's price, is met within 24 hours, and no one may pledge
  more than half of it. Starting a fund costs the starter's own pledge (at
  least the minimum pledge), and a prank priced below 2 can't be crowdfunded.
  Charging for nothing is undone: a theme that doesn't play, a bounty nobody
  collects, and a fund that doesn't fill or can't land are refunded; a
  dedication or jump that queues nothing is never charged, and one interrupted
  by a restart is refunded. Reveal covers themes once they have played, bounties
  and crowdfunded pranks, and the mod log names every buyer, every fund's
  starter and every contributor. `/shop menu` groups Music and Group play, and
  the dashboard explains the bounty, crowdfund and jump prices. To make jumping
  the queue a paid perk, restrict `/playnext` for members in Server Settings →
  Integrations. **Rolling back below v0.34.0:** the migration is additive. Only
  a crowdfund that has filled (`pending`, with pledges not yet refunded) is
  unsafe on v0.33.0, which would refund the starter the whole price and strand
  the other pledges, so this must return nothing first:
  `SELECT a.id FROM economy_actions a WHERE a.state = 'pending' AND EXISTS (SELECT 1 FROM economy_pledges p WHERE p.action_id = a.id AND p.refunded_at IS NULL)`.
  An open (`funding`) fund, a waiting theme and a standing bounty just freeze on
  v0.33.0, and are settled after rolling forward. See `docs/economy.md`.

## v0.33.0 (2026-10-21)

### Added

- **The economy, part 2: the prank shop.** Credits now buy things the bot does
  to another member for a while, under `/shop`: rename someone, lock their
  nickname, add a clown to it, drag them into your voice channel, server-mute or
  deafen them, or jail them in a channel the admin picks. A prank posts a public
  card that says "someone" unless the buyer signs it, and the mod log always
  names the buyer. Defences and a way out: a mirror bounces the next prank back
  at whoever bought it, cleanse ends what is running on you, reveal unmasks an
  unsigned buyer, and the target's card has a "Rename them back" button.
  Immunity blocks every prank aimed at its holder (a mirror they hold still
  fires first), moderators win over a prank and a moderator's server mute or
  deafen is never taken over, pranks end on their own (and survive a restart),
  and `/economy cancel` ends them early, even with the economy turned off.
  `/economy status` shows what CrackTunes needs for each prank and the last ten
  shop actions with their buyers. Prices,
  how long things last, the jail channel and the announcement channel are on the
  dashboard; each prank is sold only while CrackTunes has the permissions it
  needs. See `docs/economy.md`.

## v0.32.0 (2026-10-20)

### Added

- **The economy, part 1: credits, immunity and a coinflip.** A server can turn
  on an economy under the dashboard's Settings (off by default, free, and it
  needs a database). Members earn credits for each minute in voice with at least
  one other person (not alone, not self-deafened, not in the AFK channel), and
  for chatting, one message per cooldown; CrackTunes counts messages and never
  reads them. `/credits` shows balances, the top ten and your history, and
  handles gifts and opting out; `/shop` sells immunity from the prank shop that
  comes next; `/economy` lets moderators grant and lift immunity, and lets those
  with Manage Server adjust a balance. A 50/50 coinflip with no house edge is
  there when the server turns gambling on. Credits have no cash value. See
  `docs/economy.md`.

## v0.31.0 (2026-10-20)

### Added

- **`/downvote` is registered.** It skips the current track and records a
  dislike against that track's newest play in this server, and one dislike is
  enough to hide the play from `/playlog`. When the track has no logged play to
  dislike, it still skips and says nothing was recorded. It is refused while a
  `/gp` game is running, and dislikes do not influence autoplay (#207).
- **`/ephemeral` is registered.** No release had it before. With it on,
  `/play` replies privately, the "Joining" notice included. The channel still
  sees the public floating status message (#535).
- **`playlist_limit` in `cracktunes.toml` sets the bot-wide cap on how many
  tracks a YouTube playlist link queues.** Unset or `0` means 300, and values
  above 1000 are capped at 1000. The `PLAYLIST_LIMIT` environment variable
  overrides the file, since Docker deployments don't mount `cracktunes.toml`.
  This is the bot-wide part of #397; a per-server override and paging through
  longer playlists are not done.

### Changed

- **A YouTube playlist link now queues up to 300 tracks, not 100.** Set
  `playlist_limit` in `cracktunes.toml`, or `PLAYLIST_LIMIT` in the environment,
  to change it, and the YouTube playlist reader follows as many pages as that
  limit needs.

### Fixed

- **The bot no longer restart-loops when httpbin.org is down.** It sent two
  requests to httpbin.org while starting up and exited if either failed; it
  now makes none before connecting (#554).
- **`/downvote` disliked the wrong play.** It passed a track's id where a
  play's id belonged, so the dislike landed on an unrelated play or failed. It
  also joined voice, left the interaction unanswered and errored on a repeat
  downvote of the same play, which now just counts. See Added (#207).
- **`/play` ignored `/ephemeral` whenever it had to join voice.** Joining
  answered the command publicly first, and Discord fixes a reply's visibility
  when it is created, so the "Joining" notice and the reply were both public.
  `/play` now answers privately before it joins. `~play` stays public (#535).

## v0.30.2 (2026-10-20)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.30.2: this week's dependency updates (#613)

## v0.30.1 (2026-10-20)

### Changed

- **CrackTunes joins voice self-deafened, and no longer decrypts or decodes
  what it receives.** Nothing used the incoming audio, so the bot now shows the
  deafened icon and Discord stops sending it any. A server's event log (when it
  logs voice-state updates) will show CrackTunes deafening itself when it joins.

### Fixed

- **The old self-deafen handler is gone.** It acted only when a guild's
  self-deafen setting was off, and the setting defaults to on. Where it did
  act, it server-deafened the bot, and it panicked if the bot lacked the
  permission. It is removed, along with the unregistered `/toggle selfdeafen`
  and the unused voice receiver.

## v0.30.0 (2026-10-19)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.30.0: manual command registration for TuneTitan (#610)

## v0.29.0 (2026-10-18)

### Added

- **A mod log.** A server picks a text channel and CrackTunes posts who server-muted
  or server-deafened (and unmuted or undeafened) whom, with the moderator and their
  reason, straight from Discord's audit log; who disconnected or moved whom in
  voice, matched from the audit log by timing about 3 to 6 seconds after the change
  (Discord does not name the member, so an entry says "by one of" when it cannot be
  sure, a burst of disconnects becomes one "disconnected N of" line, a burst of
  moves it cannot tell apart posts nothing, and when it cannot tell it posts
  nothing); and who kicked, muted or let back in whom in a voice room, with the
  kick reason (still never sent to the member). Muting yourself is never logged,
  nor is anything done to CrackTunes' own voice connection. Another bot's mutes,
  deafens, disconnects and moves are logged like a moderator's, with "(bot)"
  after its name. While other voice activity overlaps the moment
  CrackTunes reads the audit log it matches nothing of that kind, so at busy
  moments some forced disconnects and moves go unlogged. Someone who leaves on
  their own isn't posted for it, but if it happens within seconds of a forced
  disconnect they can appear in its "disconnected N of" line or, rarely, be
  credited to the moderator. **Off by default, and free.** Admins with Manage
  Server turn it on with `/modlog set channel:<text channel>` or on the dashboard
  Settings page; `/modlog status` and the page list what CrackTunes still needs
  (View Audit Log server-wide; View Channel, Send Messages and Embed Links in the
  log channel). Without View Audit Log it stops fetching for about 10 minutes, or
  until the settings are saved (a save resumes it at most once a minute).
  Dashboard settings saves share the controls' rate limit. Who can read the log is
  the channel's own permissions. See `docs/rooms-and-mod-log.md`.

## v0.28.0 (2026-10-18)

### Added

- **Voice rooms.** A member joins a hub voice channel and CrackTunes moves them
  into a new room of their own, in the hub's category, named after them. The room
  gets a panel in its chat: buttons for kick (a reason of 1 to 200 characters is
  required), mute, unmute, let back in, lock and unlock, lock chat, member limit,
  rename, transfer, helpers, who can join, and claim (for a room whose owner has
  left), each with a `/room` command that does the same, and the panel lists them
  all in plain words. The owner, their helpers and server moderators (Administrator,
  Manage Channels or Move Members) may use them. A room is deleted once no human is
  left, after a delay the server picks (0, 10, 30, 60, 120 or 300 seconds, 30 by
  default), also after a restart, and a room deleted by hand is forgotten. One room
  per member, 10 seconds between new rooms, 50 rooms per server. A room is never
  more open than its category, so owners can only narrow who gets in. There is no
  deafen, because Discord cannot deafen someone in one channel. **Off by default,
  and free.** Admins with Manage Server turn it on with `/rooms setup hub:<channel>`
  or on the dashboard (server, then Settings), where the hub, room name, default
  limit and delay are set; `/rooms status` and the Settings page list the
  permissions CrackTunes still needs on the hub's category, and `/rooms off` stops
  new rooms and leaves existing ones until they empty. See
  `docs/rooms-and-mod-log.md`.

## v0.27.1 (2026-10-13)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.27.1: the dashboard signs in through catacombs 0.2 (#602)

## v0.27.0 (2026-10-13)

### Added

- **The dashboard can search for a track and add it.** The queue page has a "Find a
  track" panel that searches the server's queue, the server's history, YouTube and
  SoundCloud at once, and shows each hit with its source. Any member who can view the
  server may search (5 searches per 30 s each; external searches share a bot-wide cap).
  **Add** and **Play next** work like the other dashboard controls: the member must be
  in the bot's voice channel and the server must be premium; free servers see them
  disabled with the Patreon note. Search results are held by the bot for 10 minutes (or
  until the member's next search) and an add names a hit by id, so the browser never
  supplies a link. History hits are tracks only, never who queued them, and free
  servers' history search covers the last 24 hours. An add posts an echo line in
  Discord, unless the server has turned echoes off (`/echoes`).
- **`ops::add`**, the operation behind Add and Play next, and `remote::add` for the
  dashboard. It refuses while a `/gp` game is running or the bot is not in the member's
  voice channel, and puts a track at the end or next in line.
- **SoundCloud and yt-dlp YouTube searches run through `crack_types::ytdl_search`**,
  flat, tolerant of one bad hit and killed on timeout, instead of songbird's
  `YoutubeDl::search`.

## v0.26.0 (2026-10-11)

### Added

- **The music queue survives a restart** (#595). When the bot shuts down (a
  deploy, a clean reboot), every server connected and playing (not in a `/gp`
  game) writes its queue down. On the way back up, within 5 minutes, the bot
  rejoins the voice channel, re-queues every track it can play again (one
  with no source link is left out) with its requester, picks the current one
  up a few seconds before where it was (from the top if the seek fails),
  restores repeat, pause and autoplay, says it is back, and the now-playing
  message that was on screen loses its buttons. With an empty voice channel,
  or after a longer outage, the queue is not brought back, though the old
  now-playing message still loses its buttons. A crash is not covered: the
  queue is written at shutdown only. `/gp` games keep their own resume.

## v0.25.0 (2026-10-09)

### Added

- **`/buttons`** (admins) turns the now-playing message's buttons off or on for
  the server. On by default. Off takes them off the current now-playing
  message at once; a press on an older message (including one from before a
  restart) is answered privately that they are off.
  This is the switch for a server that restricted the music commands under
  Server Settings → Integrations, which buttons do not see.
- **One button press per person per server every 2 seconds.** A press inside
  that is ignored, so mashing a button cannot flood the channel with echo lines.

## v0.24.3 (2026-10-09)

### Fixed

- **A `/gp` song whose stream died part-way threw away what the room did with
  it** (#423). A stream that dropped before 30 seconds was treated like a link
  that never opened: guesses and 👍 actually cast on it paid nothing, and the
  reveal said the song could not be played. Now only a stream that dies within
  two seconds counts as never played. One cut short later than that is revealed
  and scored as a song, except that the submitter gets no fooled-everyone bonus,
  since too little of it played for anyone to place it.
- **A stale `/gp end` backstop could collect the next game.** Two `/gp end`s
  about ten seconds apart put the first one's clean-up inside the second game's
  window. It now collects only the game it was started for.

## v0.24.2 (2026-10-09)

### Fixed

- **A `/gp` game that could not be resumed could post its owed round results
  again on every gateway reconnect** while the database refused writes (#469).
  A game the resume closes out, lost or finished, now writes its tombstone
  first and posts its results and scoreboard only once that has landed, the
  way the lost scoreboard alone already did. If Discord then refuses the post,
  those results are not retried: once beats once per reconnect.

## v0.24.1 (2026-10-09)

### Changed

- **`/gp` sends everything through the messaging layer.** Its prompts, songs,
  reveals, results, scoreboards, picker and button answers are rendered by
  the one renderer and delivered by the courier, like the music commands
  since v0.22.0, and clippy now refuses a raw send anywhere in `/gp`. Nothing
  else about the game changes.

### Fixed

- **`/gp` song titles with `*`, `_`, backticks or `@` broke the song, reveal
  and results embeds' formatting.** They are now escaped like every other
  title since v0.22.0, and a pathological title is capped at 100 characters
  (YouTube's own limit, so a real title is never cut). Player names in
  `/gp status` are escaped too.

## v0.24.0 (2026-10-08)

### Added

- **`/gp start` no longer needs a category, and can take several.** Left out,
  the game is 🎲 Random -- what was 🎲 Mixed, now at the top of the dropdown:
  each round's prompt comes from a different category, every category comes up
  once before any comes up again, and none twice in a row. Mixed drew from all
  the prompts at once, so a category with twenty prompts came up nearly three
  times as often as one with seven. `category:☑️ Pick several…` posts a menu to
  tick the categories to draw from, then **Start**; only the host can use it,
  and it gives up after two idle minutes. In a game of more than one category,
  each round's category is shown above its prompt, and survives a restart with
  the game. From a prefix command, `!gp start 5` is five Random rounds and
  `!gp start pick` opens the menu.

## v0.23.1 (2026-10-07)

### Fixed

- Pasting the dashboard's address in Discord previewed it as Discord's own
  "CrackTunes • Discord App" sign-in card: a signed-out visit to `/` redirected
  to the login, and Discord followed the redirect to its OAuth page. `/` now
  answers signed-out visitors with a landing page that carries its own preview
  (title, description and image) and a "Sign in with Discord" link. (#589)

## v0.23.0 (2026-10-07)

### Added

- **Buttons on the now-playing message.** Pause or Resume, Skip, Repeat and
  Shuffle, as symbols only (⏸️ ▶️ ⏭️ 🔁 🔀) so the row stays on one line on a
  phone, for anyone who may use the music commands there (the music channel
  and `/gp` rules apply). A press posts an echo line naming who pressed it, as
  a dashboard control does, and the status message updates below it. Skip names
  the song it was drawn for, so an old message or two people pressing at once
  cannot skip the next song. Buttons on an old message still work after a
  restart. Restrictions set on individual commands under Server Settings →
  Integrations do not cover the buttons: the bot's own music-channel and `/gp`
  rules do.
- **`/echoes`** (admins) turns those echo lines off or on for the server, for
  buttons and the dashboard alike. On by default.
- The queue history's source filter (`/auditlog`, the dashboard) has `button`.

### Fixed

- A dashboard control that changed nothing (pausing a paused song from a stale
  tab) no longer posts an echo line.
- Outside the music channel, the refusal now names the music channel to use,
  not the channel you are already in.

## v0.22.0 (2026-10-07)

### Changed

- **The now-playing message shows when the track ends**, counted down live by
  Discord ("4:33 · ends in 3 minutes"); "Paused at 1:12" while paused; "4:33 ·
  on repeat" while the track repeats, since it has no end; and "Started … ago"
  for a live stream. `/pause`, `/resume`, `/seek` and `/repeat`, and the
  dashboard's pause, resume and repeat, bring it up to date and move it below
  their reply, as a skip does. Ticking in real time between events is a planned
  follow-up.
- **Durations in music messages read `m:ss`, or `h:mm:ss` from an hour up**
  (`/playytplaylist`'s lines, search results and `/spotify`'s track length
  included), and an unknown one is left out. `/gp` and `/uptime` keep the old
  `00:00:00` style until they move to the new layer.
- **Queue pages show titles in bold** (`[**title**](url)`, was `[title](url)`),
  like the other music messages.
- **Replies and notices carry a colour stripe by kind:** errors red, general
  notices gold (the idle-leave alert, the autoplay notices, the playlist
  progress line), the rest blue. Cards (now playing, queued, the "Finished"
  status), dashboard echo lines, the failed-track notice and embeds a command
  builds itself carry none. Before, most replies had no colour.
- **The autoplay notices and the idle-leave alert are embeds** like every other
  notice.
- **Music messages can't ping `@everyone`, a role or a user by accident.** Every
  message sent through the new layer states who it may ping, and the default is
  nobody, so an `@everyone` in a track title stays text. Sends not migrated yet
  (the welcome message, camera enforcement, `/gp`, admin) are unchanged.
- **Every music message now goes through one renderer and one delivery path**,
  and clippy refuses raw Discord sends outside `crack-core::messaging`. The
  modules not yet migrated (`/gp`, admin, settings, utility, ...) are marked and
  move in follow-ups.

### Fixed

- **A track with no title read "⏭️ Skipped to **!"**; it now reads
  "(untitled)". Blank queue lines, playlist lines, the dashboard's echo lines
  ("⏭ Skipped **** from the dashboard") and search-menu labels do too; an empty
  search-menu label would have made Discord reject the whole menu.
- **Titles with `*`, `_`, backticks, brackets, `<` or `@` broke the message's
  formatting or could ping** (`@everyone` in a title). Titles are now escaped
  everywhere they appear: skip, queued, now playing, queue pages, `/nowplaying`'s
  pointer, `/playlog`, `/myplaylog`, `/spotify`, `/playytplaylist`, failure
  notices and the dashboard's echo lines.
- **"Track duration: 00:00" and the "Estimated time until play" built on it no
  longer appear when a length is unknown.** The estimate itself was wrong: it
  counted the playing track's whole length once per track ahead, could show "∞"
  for a live stream, and could hang reading track info. It now sums each track's
  own remaining length, and is left out when any length is unknown.
- **A title is a link only when its URL is a real http(s) URL.** No more
  `[**x**]()` links to nowhere, and parentheses in a URL no longer cut the link
  short.
- **No more `RelativeUrlWithoutBase` errors in the log, or "Streaming via
  unknown" footer,** for tracks without a link or thumbnail. A thumbnail is set
  only from an http(s) URL, on `/queue`, `/remove` and `/spotify` too.
- **`/queue` no longer fails on a page of long links.** Six tracks with
  SoundCloud-length links could pass Discord's 1024-character limit for a
  field, and Discord rejected the whole reply. Every track on the page is
  still listed: when the links don't fit, the last lines show their title
  without the link.
- **A `/search` pick no longer fails when its results menu can't be deleted.**
  The pick plays, and the leftover menu is logged.
- **`/search` no longer panics on long titles in Japanese, emoji and the like.**
  Labels were cut by bytes, not characters.
- **`/play` in play-all, reverse or shuffle mode with plain keywords answered as
  if it had worked** ("Now playing ...", "No tracks in queue!"). It now says it
  can't do that, with the existing play-all failure text, and removes the
  "🔎 Searching..." placeholder.
- **`/grab` said "grabbed" even when your DMs were closed.** It now says "Could
  not send you a DM. Check that your DMs are open." With nothing playing it says
  so as an error instead of sending a "Nothing playing" DM.
- **Plain-text replies no longer carry stray ANSI colour codes.** They were
  invisible only because the container's stdout is not a terminal.

## v0.21.1 (2026-10-06)

### Fixed

- **A track that could not play now says so.** songbird ends a track it cannot
  open or decode, and the queue moved on in silence: SoundCloud's undecodable
  streams before v0.20.1 just emptied the queue. The music channel (or the voice
  channel's chat) now gets "⚠️ Couldn't play **Title**: that format isn't
  supported". Failures within 30 seconds of each other edit one message, so a
  playlist of dead links is one notice listing ten tracks and counting the rest.
  The raw error goes to the log, never to Discord. A `/gp` game reports its own
  dead songs and is left alone.
- **A track whose stream YouTube refuses gets a second try.** YouTube now and then
  answers the URL yt-dlp just resolved with `403 Forbidden` (3 of ~45 track starts on
  production over a day), and the track was skipped before a note played. Every queued
  track now re-resolves once when its stream URL is refused, which gets yt-dlp a fresh
  URL; only a second refusal skips it, with the notice above.

## v0.21.0 (2026-10-05)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.21.0: premium playback controls on the dashboard (#582)

## v0.20.2 (2026-10-05)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.20.2: one ops layer for every playback and queue change (#581)

## v0.20.1 (2026-10-05)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.20.1: SoundCloud links play again (ask yt-dlp for MP3) (#583)

## v0.20.0 (2026-10-04)

### Added

- **`/status`**, for anyone in a server, shows privately: the server's plan
  (premium, or free with its 24 hours of queue history); the bot's version and uptime;
  what's playing here (channel, title, length and how many more are queued, or idle,
  or just that a `/gp` game is on, since its titles are the answers); and the settings
  in effect (idle timeout, which premium servers never hit, volume, autopause, and this
  session's autoplay).

## v0.19.4 (2026-10-03)

### Fixed

- **Joining voice reset a server's settings in memory to defaults, until the next
  restart.** `get_or_create_guild_settings` built its defaults in the argument to an
  eager `unwrap_or`, so it ran on every call and stored the defaults over the settings
  loaded from the database, while returning the old copy. Every voice join (and
  `/volume`) did this: premium switched off, and volume, idle timeout, autopause and
  prefix fell back to defaults. The stored settings were never touched, because the
  defaults are marked as not loaded from the database and the shutdown save skips
  them. `/premium grant` on such a server then reloaded the stored row with the
  defaults' empty name, which blanked the server's stored name; the next restart
  writes it back from Discord. Present since v0.3.16.

## v0.19.3 (2026-10-03)

### Added

- **Bot owners can see any server's queue history on the dashboard**, for debugging
  and support, whether or not they're a member or have Manage Server there. The owner
  set is the one `owners_only` commands use, built by one function for both.

## v0.19.2 (2026-10-03)

### Added

- **`/premium status`** shows members with Manage Server whether their server has
  premium, privately: a thank-you for premium servers, and for free ones what free means
  (24 hours of queue history) with the Patreon plug. `/premium` is now listed to members
  with Manage Server instead of administrators; `grant` and `revoke` stay owner-only.

## v0.19.1 (2026-10-03)

### Added

- **`/premium grant` and `/premium revoke`** (bot owners only) turn premium on or off
  for any server the bot is in, by server id, from wherever the owner runs it. Before
  this there was no working way to grant premium: `/set premium` is not registered,
  because the whole `/set` command is switched off, and a database edit made while the
  bot runs is overwritten at shutdown. The v0.19.0 docs wrongly pointed at
  `/set premium true`; they now describe `/premium`.

## v0.19.0 (2026-10-03)

### Added

- **A thank-you message for premium servers** (`CrackedMessage::PremiumThanks`), which
  `Plan::plug` picks in place of the Patreon plug. Nothing sends either yet.

### Changed

- **Free servers now see 24 hours of queue history.** The dashboard's history page and
  `/auditlog` show free servers the last 24 hours, and premium servers everything. When
  older entries exist, both say older history is a premium feature and link the
  Patreon. A server whose settings haven't loaded counts as free.
- **The Patreon plugs are reworded.** They no longer say premium gates nothing. The idle
  alert, which premium servers never see, now says premium keeps the bot in the voice
  channel as long as you like.

## v0.18.0 (2026-10-03)

### Added

- **The dashboard has a queue history page.** Members with Manage Server see a
  "History" link on a server's queue page. It lists who changed the queue, how
  and when, filters by member, action, source and time, loads older entries, and
  shows new ones within 10 seconds. A running `/gp` game's entries stay hidden
  until it ends.

## v0.17.3 (2026-10-02)

### Security

- **Nothing but an http(s) link reaches yt-dlp as a link any more.** songbird's
  `YoutubeDl::new` passes its string to yt-dlp with no `--` in front, which is
  how the playlist id above became an option. Every link now goes through
  `crack_types::ytdl_for_url`, which accepts only http(s) URLs, and clippy
  refuses `YoutubeDl::new` everywhere else. Search text goes through
  `YoutubeDl::new_search` instead of six hand-built `ytsearch:` strings.

### Fixed

- **A keyword `/play` now asks yt-dlp whenever rusty_ytdl can't answer.** It
  fell back only when rusty_ytdl found nothing; an error from it returned
  straight away, and the next fallback (`ready_query`) searched with rusty_ytdl
  again, so a rusty_ytdl outage failed every keyword play. Playlists, Spotify
  lists, `/gp` and autoplay resolve through the same path and get the same
  fallback. yt-dlp is slower, but it is kept up to date with YouTube.

## v0.17.2 (2026-10-02)

### Security

- **A YouTube playlist link could make yt-dlp read files and post them to the
  channel.** The `list=` value of a `www.youtube.com` link went to yt-dlp as its
  first argument unchecked, and songbird puts no `--` before it, so
  `/optplay mode:all` with `list=--batch-file%3D/proc/self/environ` had yt-dlp
  read the bot's environment and echo every line back as "not a valid URL" --
  and the error reply posted yt-dlp's stderr, `DISCORD_TOKEN` and
  `DATABASE_URL` included, for any member to read. A playlist id must now look
  like one, and a playlist link is rebuilt from it before anything fetches it;
  `yt-dlp` gets `--` before the URL where the bot runs it itself; and no
  subprocess output reaches a user-facing error any more -- it is logged, and
  the reply says the audio couldn't be loaded. **If you run a public instance,
  rotate the bot token and the database password.**
- **Links could point the bot at private addresses.** A link to any site
  without special handling goes to yt-dlp's generic extractor, and
  `/playytplaylist` fetched whatever it was given with no timeout. Links whose
  host is, or resolves to, a loopback, private, link-local, CGNAT or other
  non-public address (`127.0.0.1` where sleevenote listens, the LAN, cloud
  metadata) are now refused, and `/playytplaylist` fetches only a validated
  YouTube playlist link, with timeouts. yt-dlp still follows redirects itself,
  so a public page redirecting inward is not covered.
- **crack-voting no longer starts without a real webhook secret.** It fell back
  to `test_secret`, and the compose file defaulted to the same value on a port
  published to every interface, so anyone could post votes for any user.
  `WEBHOOK_SECRET` unset, blank, `test_secret` or `XXXXXX` now stops it at
  startup. The secret is compared in constant time, the `authorization` header
  is no longer printed with the rest of every request's headers, a header that
  is not ASCII no longer panics the request, and bodies over 16 KiB are
  refused. **Set `WEBHOOK_SECRET` in your `.env` before upgrading**, to the
  value on top.gg's webhook page.

## v0.17.1 (2026-10-02)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.17.1: /auditlog public:true posts the history in the channel (#572)

## v0.17.0 (2026-10-02)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.17.0: /auditlog, the queue history for server managers (#571)

## v0.16.0 (2026-10-01)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.16.0: the queue audit log (#570)

## v0.15.1 (2026-09-30)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.15.1: GET /health on the web dashboard (#569)

## v0.15.0 (2026-09-30)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.15.0: a web dashboard -- the live queue, and drag to reorder (#568)

## v0.14.1 (2026-09-24)

No CHANGELOG entry was written for this release. Its merged pull requests:

- fix: the two 503s, a closed ErrorCode, and db-tests that respect DATABASE_URL (#564)
- build(deps): the 2026-09-23 batch — the cargo group and four singles (#563)

## v0.14.0 (2026-09-22)

No CHANGELOG entry was written for this release. Its merged pull requests:

- fix: stop telling users Spotify is broken when a link is just not public (#556)
- build(deps): the 2026-09-21 batch — actions, the cargo group, and sqlx 0.9 (#555)

## v0.13.1 (2026-09-19)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.13.1: a /skip panic, a stuck /play placeholder and silent /gp refusals; tests stop needing the internet (#553)
- refactor: extract crack-bf and crack-osint to their own repos, delete crack-gpt (#551)
- docker: compile dependencies in their own cached layer with cargo-chef (#542)
- ci: move every action to its Node 24 major, and let dependabot keep them there (#539)
- ci: check every PR, keep the version in one place, build images on Docker PRs (#538)
- build(deps): bump async-compression from 0.4.43 to 0.4.46 (#527)
- build(deps): bump crossbeam-utils from 0.8.22 to 0.8.23 (#531)
- build(deps): bump ipnet from 2.12.1 to 2.12.2 (#530)
- build(deps): bump libredox from 0.1.20 to 0.1.24 (#529)
- build(deps): bump small-fixed-array from 0.4.10 to 0.4.12 (#528)

## v0.13.0 (2026-09-16)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.13.0: one status message per guild follows the music; /ephemeral ships disabled (#536)

## v0.12.1 (2026-09-14)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.12.1: autoplay, play-next and the resolver fallback play again; /clean sees every bot message (#532)

## v0.12.0 (2026-09-14)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.12.0: autoplay plays YouTube's Mix, with Deezer as the fallback (#526)

## v0.11.1 (2026-09-13)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.11.1: autoplay finds a seed, and /lyrics survives a long credit (#525)

## v0.11.0 (2026-09-13)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.11.0: autoplay on crack-musicreco, without Spotify (#524)

## v0.10.5 (2026-09-13)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.10.5: camera tracking works; acting on it stays switched off (#522)
- v0.10.4: a joining /play no longer strands its Searching placeholder (#521)
- v0.10.3: ban Songbird::get — eight commands said NotConnected without checking (#520)
- v0.10.2: /diagnose answers inside a thread, judged by the thread's own bit (#519)
- v0.10.1: stop logging non-errors at ERROR (#516)
- v0.10.0: make the permission gate a type, not a comment (#514)
- ci: build the image once per merge, and drop Docker Hub (#518)
- build(deps): the 2026-09-10 batch, resolved once instead of five times (#513)
- test(crack-testing): make the live-YouTube tests manual-only, not vacuous (#471)

## v0.9.8 (2026-09-12)

No CHANGELOG entry was written for this release. Its merged pull requests:

- ci: set up Buildx in docker.yml, which the cache I added requires (#510)
- v0.9.8: VIEW_CHANNEL blocks a voice join, it does not merely degrade it (#509)
- ci: stop re-running work that already succeeded on the same tree (#508)

## v0.9.7 (2026-09-12)

No CHANGELOG entry was written for this release. Its merged pull requests:

- fix(summon): the join path never answered, and reported failure as success (#499)
- fix: the permission gate's own blind spot, and three more from ct#495's review (#497)
- v0.9.7: check permissions before joining, and explain what is missing (#495)

## v0.9.6 (2026-09-12)

No CHANGELOG entry was written for this release. Its merged pull requests:

- fix(autocomplete): truncate at the char boundary it already computed (#493)
- v0.9.5: log play history on the list paths too, and pin the enqueue surface (#492)
- v0.9.4: model extraction_silent, and retry it once (#490)
- ci: retire tarpaulin coverage, and stop httpbin owning CI's signal (#489)

## v0.9.3 (2026-09-11)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.9.3: actually write play history, and stop panicking without a pool (#487)

## v0.9.2 (2026-09-11)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.9.2: guard every settings write-back, and persist deauthorize (#484)

## v0.9.1 (2026-09-11)

No CHANGELOG entry was written for this release. Its merged pull requests:

- v0.9.1: make it safe to give production a database (#483)

## v0.9.0 (2026-09-10)

No CHANGELOG entry was written for this release. Its merged pull requests:

- feat(playback): a per-guild ownership lease for queue mutation (#479)

## v0.8.0 (2026-09-10)

### Added

- **Every `/gp` round ends with its results.** Once a round's last song has been
  revealed, and before the next prompt goes up, a round-results embed sums the
  round up at the bottom of the channel: each song with who submitted it, who
  guessed it and its 👍, with "fooled everyone" and "played in full" marked;
  what the round paid each player; and the scoreboard. Each song's own reveal is
  still an edit of that song's message, which after five songs left the results
  scattered up the channel behind the next prompt. The five-second breather
  that already sat between songs now sits between the results and the next
  prompt too. A round nobody submitted to has nothing to sum up and posts none.
  `/gp start ... results:false` turns the embed off and has the game as it was,
  except with `reveal:round`, where the results are the reveal and stay on.
  The results survive a restart: the game is written down again once they are
  posted, and a bot that comes back to a round that never got them -- or to a
  game that finished without its last results and scoreboard going up -- posts
  them first. (#433)
- **Submitters are now revealed at the end of the round, not after each song.**
  Every name is held until the round's last song has played, and the
  round-results embed is the reveal. With the reveal after each song, the last
  song of a round is never a guess
  -- everyone has one song in, so by the final one the room knows by
  elimination, and with three players the second is a coin flip. While a round
  is held, a song's end shows only that it is over and its 👍; the scoreboard on
  it, and on `/gp status`, stays as it stood when the round began, since a
  player up a hundred after song one either guessed it or was the one nobody
  guessed. `/gp start ... reveal:song` is the old reveal after each song. (#450)

- **`/gp` games survive a restart.** A game is written to Postgres each time a
  song is submitted and each time a song ends, and a bot that comes back within
  five minutes picks it up where it was: a submission window with whatever time
  was left on it, or the song that was playing from the top, with the scoreboard
  intact. Nothing on the interaction or playback path waits on the database; a
  single writer task drains the writes in order, and shutdown drains it before
  the pool closes. A game down longer than five minutes, or whose voice channel
  has emptied, is not brought back -- its scoreboard as it stood is posted with a
  line saying it was lost to an outage. Guesses and 👍 on the song that was
  playing are not saved: that song plays again and the room casts them again.
  Every game ever played stays in the `gp_*` tables as history. Without
  `DATABASE_URL` the game runs in memory exactly as before. (#431)

### Changed

- **`/gp voteskip` and `/gp votefull` no longer say who voted.** Both answered
  in public as a slash-command reply, which Discord renders under "*name* used
  `/gp voteskip`" -- so the room saw exactly who wanted the song gone, in a game
  whose whole premise is that people submitted something embarrassing. The
  confirmation (and any error, such as "you already voted") now goes to the
  voter alone, ephemerally, the way `/gp submit` answers; the room gets a plain
  message in the game's channel that names nobody: "someone voted to skip this
  song -- *n* more and it's gone". A vote that carries, or a submitter pulling
  their own song, is still announced to the room, but as a channel message
  rather than a reply, so the last voter is not named on that either. The
  prefix form of either command answers the voter by DM, since a prefix
  invocation has no ephemeral reply -- though the `!gp voteskip` message itself
  is in the channel, so the slash form is the one that keeps a vote to
  yourself. (#433)

### Fixed

- **A `/gp` round could play its songs in the same order as the round before.**
  Each round's order was an independent uniform shuffle, which with three
  players repeats the previous round's order one time in six and keeps someone
  in the same slot two times in three -- and once a room has noticed, the
  position in the round says whose song it is before a note has played. The
  order is now drawn against the previous round: nobody keeps the slot they had
  last time. Two-song rounds are left alone, since forbidding the repeat there
  would make the rounds alternate, which is a tell of its own. (#450)
- Scoring is now one function of a song as it stands -- guesses, likes, the
  full-song vote, and whether it played at all -- used by the reveal, the round's
  results and the held-back scoreboard alike, so they cannot disagree. Whether a
  song failed to play is saved with the game, so a resumed game still pays
  nothing for it.

## v0.7.0 (2026-09-08)

### Added

- **Spotify links play.** Pasting a Spotify track, album or playlist link into
  `/play` or `/gp submit` now resolves it instead of failing. Resolution goes
  through [sleevenote](https://github.com/cycle-five/sleevenote), which needs no
  Spotify credentials; the songs themselves are still found on YouTube, exactly
  as the old path did. `/spotify` and `/playlist loadspotify` were moved onto the
  same resolver, so all four commands now agree about what a link means and
  report a failure the same way.
- A Spotify failure now says which failure it was: not configured, unreachable,
  no such link, lookup broken, or timed out. Previously a Spotify link in
  `/gp submit` produced a **yt-dlp** error about a URL yt-dlp was never going to
  be able to fetch, and one in `/play` produced a Spotify *auth* error.
  Podcast episodes inside a playlist are skipped rather than guessed at, and a
  link that resolves to nothing playable says so.
- `SLEEVENOTE_BASE_URL` is documented, including what its localhost default
  means in Docker Compose, where the bot's own localhost is not the sleevenote
  container.

### Changed

- `/gp submit` refuses an album or playlist link rather than silently submitting
  its first track. Which song a player submits is the whole game, so choosing one
  for them would replace their move with ours and they would never know.
- The rspotify Spotify path is retired. It could not authenticate -- Spotify
  stopped issuing Web API credentials around December 2025 -- and every
  resolution path now goes through sleevenote, so ~240 lines of unreachable
  extraction code are gone. What remains of rspotify is autoplay's
  recommendations, which sleevenote has no endpoint for and which already
  degrades with a message saying so.

### Fixed

- Locale-prefixed Spotify links -- `/intl-de/track/<id>`, which is what
  Spotify's own web player hands out to much of the world -- were rejected as
  invalid. The old regex read `intl-de/track` as the entity kind.
- `spotify:album:<id>` and `spotify:playlist:<id>` URIs were rewritten into
  `/track/<id>` URLs and looked up as tracks, which found nothing. The kind is
  now read from the URI.

## TODO:

- [ ] /changenicks command. Renames all users in the guild
      to a random nick name from a themed list of names. Use your
      own custom list, or choose from one of the many I've
      pre-curated and use in my own server.
- [ ] Codebase architecture documentation.
- [ ] Support discordbotlist.com (voting service).
- [ ] Decide on whether to use ephemeral for admin messages.

## v0.6.3 (2026/09/07)

### Added

- **`/gp` plays a clip of each song** rather than the whole thing: 45 seconds starting 30
  seconds in, by default. The first half-minute of a song is usually an intro that gives a
  guesser nothing, so skipping it makes the clip *more* guessable, not less, and a round
  moves at the pace of a party game. `/gp start ... clips:false` plays songs whole;
  `clip_start` and `clip_length` tune the clip and are ignored when `clips` is off. A song
  shorter than the offset is played from as late as it can be rather than seeked past its
  own end, which would come back as an immediate `End` and read as a dead link.
- **`/gp votefull`** — a majority of the voice channel votes to hear the current song in
  full instead of just its clip, and the submitter takes +50 for it. Same pool as
  `/gp voteskip`; the submitter cannot vote for their own song, since that is voting
  themselves the bonus.

### Changed

- The "did the room actually hear it" bar is now relative to how much of the song was meant
  to play -- half of it, capped at the previous flat 30 seconds. A 45-second clip needs 22,
  where the absolute rule would have wanted two thirds of the clip and a 20-second clip
  could never have cleared it at all. The dead-link versus fooled-everyone split in #423 is
  a separate question and is untouched.

### Fixed

- **Guild settings never loaded on a bot in more than a handful of guilds.**
  Settings were loaded from `CacheReady`. serenity emits that event from inside
  `GuildCreate` handling, and only when `cache.unavailable_guilds` has drained to
  exactly zero -- every guild in the `Ready` payload having checked in. A single
  guild that is down at startup, or one the bot was removed from while offline,
  and it never fires at all for the life of the process. `GuildDelete` puts a
  guild back into that set, so even a cache that completes once can lose the
  condition permanently.

  At thirteen guilds that barrier clears every time. At a hundred and fifty it
  effectively never does -- measured on the deployed bot, where 155 `GuildCreate`
  events arrived and `CacheReady` never fired once.

  Settings now load per guild from `GuildCreate`, which is also correct for guilds
  that recover from an outage or are joined while the bot is running. The camera
  status loop moved to `Ready`, which always fires and already carries the guild
  ids it needs.

  Latent rather than active: with no `DATABASE_URL` there are no stored settings
  to miss, and defaults are materialised lazily on first use. With a database
  configured it would have been destructive -- settings never loaded, defaults
  created lazily, and the shutdown handler writing those defaults back over the
  stored rows on every restart.

## v0.6.2 (2026/09/06)

### Fixed

- **Guild settings never loaded when running without a database.** The ready
  handler unwrapped `Data::database_pool`, which is `None` whenever
  `DATABASE_URL` is unset -- a configuration the bot otherwise supports and the
  one production runs in. The unwrap panicked once per guild, so no guild ever
  got settings, and every one silently fell back to library defaults for its
  prefix and everything else.

  It panicked on a Tokio worker rather than the main thread, so the process
  survived and the bot looked healthy. That is why this went unnoticed: the
  symptom was indistinguishable from the graceful degradation that was intended.

  Settings are now built from defaults and overlaid from the database when one
  is configured, which is the shape the older `_load_guilds_settings` already
  used. A database error falls back to defaults rather than taking the task
  down, and a missing pool is reported once at startup instead of being silent.

## v0.6.1 (2026/09/05)

### Fixed

- **Nothing played.** Every track failed with songbird reporting `Preparing -> Errored`
  and `play_time: 0ns`, which `/gp` faithfully reported as "never played" and which the
  music commands reported as nothing at all. Three separate faults, all in the path
  between a resolved track and audio:
  - `rusty_ytdl` was pinned to a fork last pushed 2025-02-01, which asks YouTube's
    `youtubei/v1/player` with the WEB client context. That now returns HTTP 400. Repinned
    to upstream `bfd7fed` ("use android_sdkless player by default"), which gets past it.
  - Past the 400, the googlevideo URL `rusty_ytdl` hands back is fetched as `c=ANDROID`
    and returns HTTP 403. songbird then has an empty stream and symphonia reports
    `probe reach EOF at 0 bytes` followed by `no suitable format reader found` -- which
    reads like a codec fault and is a fetch fault. Playback now goes through songbird's
    `YoutubeDl` (yt-dlp), whose URL serves 206.
  - yt-dlp could never have run anyway: the image installed `yt-dlp_linux`, the glibc
    build, onto an Alpine (musl) base, so the binary was present and unexecutable. It is
    `yt-dlp_musllinux` now, and the build asserts `yt-dlp --version` so choosing the wrong
    build fails the build rather than the bot.
- `deno` is in the image. YouTube extraction without a JavaScript runtime is deprecated
  upstream and silently drops formats. Alpine's build is musl-native, unlike deno's own
  releases.

### Changed

- Every playback path now builds its songbird `Track` through `build_track`.
  `queue_resolved_track_back` and `resolve_query_to_tracks` each constructed their own
  source inline, so changing the source in `build_track` fixed `/gp` and left `/play`
  silent. One construction site now, and the duplicated `TrackData` assembly is gone.

## v0.6.0 (2026/09/05)

### Added

- **`/gp` — "What's your song?" party game** (alias `/guiltypleasure`, category Games).
  The host runs `/gp start <category> [rounds] [timer]` in a voice channel, picking one of
  seventeen prompt categories (🥹 Nostalgia, 🔥 Slightly More Dangerous, 🎶 The Really Good
  Game Prompts, 🚗 Car / Driving, 🌿 Altered-State / Chill, 😭 Emotional, 🤢 Bad Music,
  🎧 Hyper-Specific, 🖤 Weirdly Revealing, 😂 Game Chaos, ⚡ One-Worders, 🎤 Social / Go-To,
  😈 Guilty Pleasures / Secret Taste, 💋 Sex / Romance / Attraction, 🥀 Emotional Damage,
  🕺 Chaotic / Funny, 🧠 Personality Reveals) or 🎲 Mixed.
  Each round the bot posts a prompt ("What song do you cry to?") with a live countdown;
  everyone in the voice channel secretly submits one song with the ephemeral, slash-only
  `/gp submit <song>` (resubmitting replaces it). The window closes on the timer (default
  3 minutes, 30-second warning), as soon as every non-bot member of the voice channel has
  submitted, or when the host runs `/gp close`. The round's songs then play back-to-back
  with the requester hidden ("(auto)" in the now-playing/queue embeds); under each song a
  dropdown asks who submitted it and a 👍 button lets people like it. When the song ends
  the message is edited with the reveal, likes and scores. `/gp skip` (host) ends a song
  early, `/gp status` shows the prompt, who has submitted/guessed, likes and scores,
  `/gp end` (host or Manage Server) aborts. Scoring: +100 per correct guess, +100 to the
  submitter if nobody guessed them, +10 per 👍. A one-song round is likes-only; an empty
  round is skipped. Scores are in memory for the game only. While a game runs,
  music commands that would take playback out of the game's hands (`play`, `skip`,
  `voteskip`, `stop`, `pause`, `seek`, `repeat`, `leave`, `summon`, ...) are refused with
  a pointer to `/gp skip` / `/gp close` / `/gp end`, autoplay and autopause are
  suspended, and the game is discarded if the bot is disconnected from voice. `/resume`
  is deliberately left open as an escape hatch. Prompts are compiled in from
  `crack-core/src/commands/music/gp_prompts.json`.
- `/gp voteskip` ends the current song once a strict majority has voted, so a song can be
  moved past without the host. The song's own submitter does not vote on it: running the
  command on your own song pulls it outright, and the submitter is left out of the pool
  the majority is measured against, so a two-person channel still only needs the one
  eligible voter. Votes belong to the song and are cleared with it.
- The game is closed to spectators: acting on a running game requires being in its voice
  channel *and* having submitted a song. Submitting is how you join, and it sticks for the
  rest of the game, so sitting a round out does not put you back outside it. This applies
  to the guess dropdown and 👍 as well as to the subcommands, so someone who never submits
  can no longer guess their way to winning a game. `/gp end` is exempt from both checks so
  an admin can always stop a game from outside it, and the host can read `/gp status`
  before submitting.

### Changed

- `TrackEndHandler` now forgets skip votes before applying autopause, rather than after.
  The two are independent, and the order changed only so the `/gp` early-return could sit
  between them; guilds that never use `/gp` see no behaviour change.
- `IdleHandler` no longer counts a guild as idle while a `/gp` game is running. A
  submission window is silent by design, and at the default ten-minute idle timeout a long
  window would disconnect the bot mid-round and take the game with it.

### Fixed

- Ending a game no longer starts autoplay. `/gp end` removed the game before stopping
  playback, so the resulting `TrackEvent::End` reached the global handler with no game to
  find and was treated as an ordinary track ending -- in an autoplay guild, dropping an
  unrelated recommended track in on top of the game ending. Because `TrackHandle::stop()`
  only queues the `End` for the driver, the game now stays in the map until that event
  actually lands and the global handler collects it; `/gp end` no longer removes it itself,
  with a short backstop for the case where the event never arrives.
- A song whose stream dies part-way through is scored normally again. Any `Errored` state
  counted as "never played", so a stream that failed two minutes in discarded everyone's
  guesses and 👍 and told the room it never played. A failure now only skips scoring if
  less than 30 seconds played -- long enough that "the room heard it" is true, rather than
  paying the submitter the fooled-everyone bonus for a song that died in the first
  fraction of a second and nobody could have guessed.
- `/gp voteskip` could not reach a majority in a channel where anyone had not submitted.
  Only players may vote, but the majority was measured against the whole voice channel, so
  the bar counted people who could not help clear it: one non-submitter in a channel of
  three made the song unskippable by vote. The pool is now the players in the channel other
  than the song's submitter.

## v0.4.1 (2026/08/23)

### Security

- Cleared the four Dependabot alerts v0.4.0 left behind. protobuf 2.28 -> 3.7.2
  (via prometheus 0.13 -> 0.14), idna down to 1.1 only (via whois-rust 1.6 -> 3.1),
  and lru 0.12.5 -> 0.16.4 by dropping the `cycle-five/ipinfo-rs` fork for upstream
  ipinfo 3.5 -- upstream had since removed the openssl dependency the fork existed
  to avoid. The fourth, a libcrux panic, is unreachable: davey supports only the
  AES-128-GCM ciphersuite, so ChaCha20Poly1305 is never selected.
- Every workflow now declares an explicit `permissions:` block.

### Dead features repaired

Three optional features had rotted into a state where turning them on would not
compile. `-A warnings` and a lint workflow that had been auto-disabled for
inactivity meant nothing complained.

- **`crack-metrics`** was `[]`, so it never enabled `dep:prometheus`;
  `pub mod metrics;` was commented out of lib.rs, so `crate::metrics` did not exist
  for `utils.rs` to import; and the module held a private, unreferenced
  `metrics_handler` returning a `warp::Reply`, a crate crack-core does not depend on.
- **`crack-telemetry`** was `[]` as well, while `init_telemetry` referenced
  `JsonStorageLayer`, an undefined `formatting_layer`, and an OTLP
  `set_text_map_propagator` -- all left dangling when the opentelemetry imports were
  commented out. It now means structured JSON logs: `tracing-bunyan-formatter`
  behind the feature, with `SERVICE_NAME` finally used as the bunyan service name.
  The propagator call is gone rather than pulling in opentelemetry to feed a tracer
  nothing reads.
- **`crack-metrics` in crack-cli** was an empty feature that gated one dead const;
  it now forwards to `crack-core/crack-metrics`.

`cargo clippy --all-features` is clean for the first time in a long while, and
`rust-clippy.yml` -- disabled by GitHub for inactivity since 2025-11-30 -- is
enabled again now that it has something green to report.

## v0.4.0 (2026/08/22)

### Toolchain

- Builds on **stable Rust 1.98** (`rust-toolchain.toml` was pinned to `nightly`).
  The only nightly feature in use was `fmt_internals` / `formatting_options`,
  and only inside one test that Debug-formatted an embed.
- `.cargo/config.toml` no longer sets `-A warnings` (it was hiding every lint in
  the workspace) or `--cfg proc_macro_c_str_literals` (nothing reads it now).
- Dockerfile builder moved to `rust:1.98.0-alpine3.22`.
- **The workspace is clippy-clean again**, which it had not been in a long time.
  With `-A warnings` gone, `cargo clippy --all -- -D warnings` -- what the lint
  workflow actually runs -- surfaced roughly 120 warnings, and `cargo fmt --check`
  another 33 hunks. Notable substance behind the noise: six `unnecessary_unwrap`
  sites that unwrapped a value right after testing it (the voice-state handler's
  channel-change branch is now a `match` on the pair, and no longer panics when a
  member is missing from both the old and new state), stale `#[allow]`s for a lint
  clippy has since removed, and dead imports. The three `large_enum_variant`
  offenders (`QueryType`, `MessageOrReplyHandle`, `CommandOrMessageInteraction`)
  carry a documented `#[allow]`: boxing them is worth doing, but it touches every
  construction and match site and belongs in its own change.

### Dependencies

- **Dropped the `CycleFive/*` forks of serenity, songbird and poise** in favour
  of upstream. The serenity mirror had no custom commits and was ~30 behind;
  the songbird mirror pointed at the identical upstream commit; the poise fork
  differed only by a stale `rev` pin. Since songbird 0.6 and poise both resolve
  serenity from `serenity-rs/serenity`, keeping the mirror forced two
  incompatible copies of serenity into the dependency graph.
- Removed the `[patch.crates-io.serenity-voice-model]` entry: that subcrate no
  longer lives in the serenity repo, and the patch broke resolution outright.
- serenity 0.12.5-next, songbird 0.4.5 -> 0.6, serenity-voice-model 0.2 -> 0.3,
  tokio 1.42 -> 1.53, sqlx 0.8.2 -> 0.8.6, async-openai 0.26 -> 0.41 (dropping
  the fork and the `backoff` patch), vergen-gitcl 1.0 -> 10.0, extract_map
  0.1 -> 0.3.

### API migration (serenity `next`, songbird 0.6, poise)

- `ChannelId` split into `ChannelId` (guild channels) and `GenericChannelId`
  (anything you can send a message to).
- `EventHandler`'s per-event methods collapsed into a single `dispatch`;
  poise dropped `FrameworkOptions::event_handler`, so the event log/router is
  driven from the serenity handler now.
- Components v2: top-level components are `CreateComponent`, with action rows
  as one variant.
- `MessageUpdateEvent` is now `{ message }`; `GuildChannel` gained a flattened
  `base`; `FullEvent::snake_case_name()` gave way to `strum::IntoStaticStr`.
- poise no longer accepts `usize` command arguments; affected commands take
  `u32` and convert at the boundary.

### Fixed: playlists

- **Playlists had stopped resolving entirely.** `rusty_ytdl` 0.7.4 looks for
  `playlistVideoRenderer` entries in `ytInitialData`; YouTube has since moved
  playlist listings to `lockupViewModel`, so every playlist failed with
  `PlaylistBodyCannotParsed`. Added `crack-testing`'s `yt_playlist` module,
  which reads the playlist page directly, understands both shapes, and follows
  continuations (also moved, to `continuationItemViewModel`) for playlists
  longer than one page. rusty_ytdl remains the fallback.
- **Playlist loading is no longer serial.** The play path used to discard the
  metadata the playlist fetch had already returned and re-resolve every entry
  one at a time, spawning a `yt-dlp` subprocess per track. Entries now carry
  their metadata straight from the listing, and anything that does need
  resolving (keyword lists, Spotify tracks) goes through `resolve_track_many`,
  which runs `RESOLVE_CONCURRENCY` lookups at a time and preserves order.
- Keyword resolution no longer follows its search hit with a redundant
  `get_info` round trip -- that doubled the cost of every Spotify playlist
  track for metadata the search already returned.
- The first track of a playlist is queued on its own so playback starts
  immediately, and progress edits are throttled instead of one-per-batch
  (Discord rate-limits edits per channel).
- A single unresolvable entry (deleted, private, region-locked) is skipped and
  logged instead of aborting the whole playlist load.
- Batch enqueues take the call lock once rather than once per track.

## v0.3.16 (2024/12/12)
- Commands each show up and work only where they are supposed to (guilds, dms, etc).

## v0.3.16-alpha.3 (2024/12/09)
- re-enable the commands that were disabled in the last release
  for the serenity-next branch.
- Got the rusty_ytdl library with the compose to an Input working.
  The result is the bot starts up and responds and queues songs much faster.
- Youtube suggestions are now working again.

## v0.3.16-alpha.2 (2024/12/01)
- [x] update to serenity-next branch

## v0.3.15-alpha.1 (2024/11/23)
- [x] bug fix patch 

## v0.3.14 (2024/11/05)
- [x] Big refactor, moving a lot of the code into modules.
- [x] crack-testing module for testing and developing new features without
  affecting the main bot.
- [x] crack-types module for shared types. New modules can depend on this
  to avoid circular dependencies.
- [x] Auto complete for `/play` brings up actual youtube search results.

## v0.3.13 (2024/09/19)
- Dependency updates

## v0.3.12 (2024/09/12)

- [x] `/movesong` command
- [x] `muteall` command to server mute all other people in a call (Admin only)
- [x] `@bot` mention works like a prefix.
- [x] default to playing the album version of songs where possible.
- ~~[ ] Add setting for whether or not to look for album version of song.~~ (reverted moved to next release)
- [x] Large refactoring of code into more modules
- [x] Test Coverage > 24%.

## v0.3.11 (???)

- ???

## v0.3.10 (2024/07/28)

- [x] performance improvements.
- [x] All milestones recorded as GitHub issues.
- [x] Add help option to all commands.
- [x] Added back in internal playlist support. 
- [x] `/playlist create <playlistname>` Creates a playlist with the given name
- [x] `/playlist delete <playlistname>` Deletes a playlist with the given name
- [x] `/playlist addto <playlistname>` Adds the currently playing song to <playlistname>
- [x] `/playlist list` List your playlists
- [x] `/playlist get <playlistname>` displays the contents of <playlistname>
- [x] `/playlist pplay <playlistname>` queues the given playlist on the bot
- [x] `/playlist loadspotify <spotifyurl> <playlistname>` loads a spotify playlist into a Crack Tunes playlist.

## ~~v0.3.9~~

- internal testing version, publicly skipped
- i.e. git branches got fucked and this was easier

## v0.3.8 (2024/07/17)

- [x] Looked at rolling back to reqwest 2.11 because it was causing problems.
      Decided to stick with 2.12 and keep using the forked and patched version
      of serenity, poise, songbird, etc.
- [x] Pulled in songbird update to support soundcloud and streaming m8u3 files.
- [x] More refactoring.
- [x] Brainf\*\*k interpreter.
- [x] Switched all locks from blocking to non-blocking async.
- [x] Unify messaging module.
- [x] Fixed repeat bug when nothing is playing.
- [-] Change `let _ = send_reply(&ctx, msg, true).await?;`
  to `ctx.send_reply(msg, true).await?;` (half done)
  ...
  For next version...

## v0.3.7 (2024/05/29)

- crackgpt 0.2.0!
  Added back chatgpt support, which I am now self hosting for CrackTunes
  and is backed by GPT 4o.
- Use the rusty_ytdl library as a first try, fallback to yt-dlp if it fails.
- Remove the grafana dashboard.
- Switch to async logging.
- Add an async service to handle the database (accept writes on a channel,
  and write to the database in a separate thread).
  Eventually this could be a seperate service (REST / GRPC).

## v0.3.6 (2024/05/03)

- Music channel setting (can lock music playing command and responses to a specific channel)
- Fixes in logging
- Fixes in admin commands
- Lots of refactoring code cleanup.

## v0.3.5 (2024/04/23)

- Significantly improved loading speed of songs into the queue.
- Fix Youtube Playlists.
- Lots of refactoring.
- Can load spotify playlists very quickly
- Option to vote for Crack Tunes on top.gg for 12 hours of premium access.

## v0.3.4

- playlist loadspotify and playlist play commands
- Invite and voting links
- Updated serenity / poise / songbird to latest versions
- Refactored functions for creating embeds and sending messages to it's own module

## v0.3.3 (2024/04/??)

- `/loadspotify <spotifyurl> <playlistname>` loads a spotify playlist into a Crack Tunes playlist.
- voting tracking

## v0.3.2 (2024/03/27)

- Playlists!
- Here are the available playlist commands
  - `/playlist create <playlistname>` Creates a playlist with the given name
  - `/playlist delete <playlistname>` Deletes a playlist with the given name
  - `/playlist addto <playlistname>` Adds the currently playing song to <playlistname>
  - `/playlist list` List your playlists
  - `/playlist get <playlistname>` displays the contents of <playlistname>
  - `/playlist play <playlistname>` queues the given playlist on the bot
- Added pl alias for playlist
- Added /playlist list
- Fixed Requested by Field
- JSON for grafana dashboards

## v0.3.1 (2024/03/21)

- Fix the requesting user not always displaying
- Reversed order of this Change Log so newest stuff is on top

## ~~0.3.0-rc.6~~

## 0.3.0

- Added more breakdown of features which can be optionally turned on/off
- Telemitry
- Metrics / logging
- Removed a lot of unescesarry dependencies

## 0.1.4 (crack-osint) (2024/03/12)

- osint scan command to check urls for malicious content

## 0.3.0-rc.5 (2024/03/09)

- cargo update
- GuildId checks
- user authorized message
- adding scan command
- add feature for osint
- make admin commands usable by guild members with admin
- add dry run to rename_all

## 0.3.0-rc.4

- fix storing auto role and timeout I think
- download and skip together
- ~~try to finally fix this fucking volume bug~~
- fix loading guild settings
- add pgadmin to docker compose
- ~~fix volume~~ (volume is still broken)

## 0.3.0-rc.2

- [x] Clean command
- [x] Bug fixes
- ~~[ ] Down vote~~ (not working)

## 0.3.0-rc.1

- [x] Dockerized!
- [x] Refactored settings commands.
- [x] Storing and retrieving settings from Postgres.
- [x] Updated dependencies to be in line with current.

## ~~0.2.13~~

- ~~[] Port to next branch of serenity~~
- ~~[] Flesh out admin commands~~

## ~~0.2.12~~

## ~~0.2.6~~

Didn't really track stuff here...

## 0.2.5

- ~~[] Shuttle~~
- ~~[] Reminders~~
- ~~[] Notes~~

## 0.2.4 (2023/07/17)

- [x] Bug fixes.
- [x] Remove reliance on slash commands everywhere.
- [x] Remove shuttle for now

## 0.2.3

- [x] Bug fixes (volume)
- [x] Shuttle support (still broken)

## 0.2.2 (2023/07/09 ish)

- [x] Welcome Actions
- [x] Play on multiple servers at once

## 0.2.1 (2023/07/02)

- [x] Play music from local files

## 0.2.0

- [x] Play music from YouTube
- [x] Play music from Spotify (kind of...)
