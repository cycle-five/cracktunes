![CrackTunes](./docs/logo.png)

A hassle-free, highly performant, host-it-yourself, cracking smoking Discord music bot

[![builds.sr.ht status](https://builds.sr.ht/~cycle-five.svg)](https://builds.sr.ht/~cycle-five?)
[![GitHub CI workflow status](https://github.com/cycle-five/cracktunes/actions/workflows/ci_workflow.yml/badge.svg)](https://github.com/cycle-five/cracktunes/actions/workflows/ci_workflow.yml)
[![Dependency status](https://deps.rs/repo/github/cycle-five/cracktunes/status.svg)](https://deps.rs/repo/github/cycle-five/cracktunes)
[![MIT License](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/cycle-five/cracktunes/blob/main/LICENSE)
[![Rust Version](https://img.shields.io/badge/rustc-1.78-blue.svg)](https://github.com/cycle-five/cracktunes/)

## Aknowledgements

Thanks to the guys over at [alwaysdata](https://www.alwaysdata.com/) for hosting the website, web portal, email, etc for this project for free, in their [Open Source](https://www.alwaysdata.com/en/open-source/) program.

## Deployment

### Usage

- Create a bot account.
- Put its **token** in a `.env` as `DISCORD_TOKEN`. **That is the only required
  variable** — the bot starts and plays music with nothing else set.

Everything below is optional, and the bot degrades rather than failing without it:

| variable | what you lose without it |
| --- | --- |
| `DATABASE_URL` | play history, track reactions, playlist storage, guild settings that survive a restart, queues that follow people between servers (`/myqueue`), Aux Anonymous (`/aa`) games that survive one too, and the autoplay cache |
| `SLEEVENOTE_BASE_URL` | Spotify links in `/play`, `/aa submit`, `/spotify`, `/playlist addto` and `/playlist loadspotify` |
| `MUSICATLAS_API_KEY` | musicatlas as autoplay's last resort, asked only when YouTube's Mix and Deezer both have nothing. It also needs `DATABASE_URL`, where its daily budget is counted |
| `OPENAI_API_KEY` | ChatGPT commands |
| `VIRUSTOTAL_API_KEY` | OSINT URL checking |

`COMMAND_REGISTRATION` decides how the slash commands reach Discord. `global`, the default, registers every command globally at startup. `manual` registers only `/register` globally, for members with Manage Server: a server gets the rest when one of them runs `/register` and presses *Register in guild*, and keeps them (refreshed at each startup) until *Delete in guild*. Before switching a bot back to `global`, press *Delete in guild* in each server that registered, while it is still `manual`: those servers keep their own copy of the commands, and Discord would show every command twice. TuneTitan, the beta bot, runs `manual`, so it only shows up in the servers testing it.

During Aux Anonymous (`/aa`, once `/gp`), press **💾 Save** next to 👍 to keep the current song in your
private saved list. Anyone in the game's voice channel can save, including the
submitter. Saves need `DATABASE_URL`, persist immediately, and repeated clicks
keep a single entry. The button is available while the song plays. After the
game, `/aa saved` queues your list in full in your voice channel; the list
follows your account across servers.

`/playlist` keeps named lists of songs. `addto` adds the song that's playing,
or what its `song` option finds (a search, or a link to a song, album or
playlist), or all of another of your lists (`playlist`), and skips songs the
list already has. `loadspotify` saves a Spotify playlist, album or track the
same way. A new name makes the list. `create`, `list`, `get` and `delete`
manage lists, `remove` takes one song out of a list (give its number from `get`,
or words from its title or artist), and `play` queues one. Lists are private,
only you see the replies, and they follow your account across servers. `addto`
and `loadspotify` take at most 300 songs from a link, and `play` queues at most
300 songs at a time, unless the bot's owner sets `playlist_limit`. Needs
`DATABASE_URL`.

### Your queue follows you

The songs you ask for are your queue. Join a voice channel in another server and
run `/play` with nothing after it, and your songs come along; `/play` with a
song brings them too, and adds it at the end. The song that's playing comes
with them when it is yours, and picks up where it was, a few seconds early.
When you have been out of the bot's voice channel for two minutes, your queue is
saved to your account; a song of yours that's playing finishes, and still comes
along if you take your queue somewhere before it ends.
`/clear`, `/stop` and `/leave` delete the queue of whoever runs them and save
everyone else's (`/clear` lets the current song finish). You have two queues:
the current one, and one waiting behind it. When your queue leaves a server, a
copy of your songs stays there so the room doesn't go quiet, unless the bot's
owner sets `queue_sticky` (`QUEUE_STICKY`) to `off`. Uploaded files and paid
plays never move.

| command | does |
| --- | --- |
| `/play` | with no song: brings your queue here, or resumes it |
| `/myqueue show` | your queues, where each is, and its first ten songs |
| `/myqueue new [name]` | a new queue in front; the current one waits behind it |
| `/myqueue save` | saves your queue, to bring it back anywhere; by default a copy keeps playing where it was |
| `/myqueue here` | brings your queue here, as `/play` with no song does |
| `/myqueue switch <queue>` | brings the waiting queue forward, saving the current one |
| `/myqueue rename <name>` | names your current queue |
| `/myqueue remove <number>` | removes one song, numbered as `show` numbers them |
| `/myqueue clear` | deletes your current queue and its waiting songs, and your copy of them in this server |

Only you see the replies of `/myqueue`. Queues that survive a restart need
`DATABASE_URL`; without it songs stay in the server they were asked for in.

Guess the Statistic (`/aa start mode:Guess the Statistic`) is a mode of Aux
Anonymous that asks who in the voice channel a fact from the server's queue
history is about. It is off on every server until someone with Manage Server
runs `/aa statistic allow:true`, because it shows who queued what. It needs
`DATABASE_URL`, and a game does not survive a restart.

Finish the Lyrics (`/finishlyrics start`) plays a song in voice and cuts it
off at a lyric cue; players then have the pack's answer window to privately
finish the line they heard, typed or with `mode:multiple-choice`. It needs an
idle music queue, `yt-dlp` and `ffmpeg` on PATH, and song packs: one `.json`
file per pack in the folder named by `finish_lyrics_packs_dir` in
`cracktunes.toml` or `FINISH_LYRICS_PACKS_DIR` in the environment. No packs
ship with the bot, because lyrics are copyrighted; mount your own folder in at
deploy time. `docs/finish-lyrics/example-pack.json` shows the format with a
public-domain song, and `crack-core/src/commands/music/finish_lyrics/packs.rs`
describes it. Anyone who may use the music commands can stop a game with
`/finishlyrics end`.

Connections (`/connections start`) is for building the queue together. Players
take turns adding a song that connects to the one before it, and say how: a
shared word, the same producer, a cover, anything they can explain. Only people
who press Join or use `/connections join` play; `/connections leave` stops, and
`/connections kick` (Manage Server) removes someone until the next game. Each
turn opens when the song to connect to starts playing, so the game never queues
more than one song ahead. Use `/connections add` or the "Add a song" button;
each card suggests an idea for whoever is stuck, and no song is used twice.
Someone who takes longer than `turn_time` (120 seconds unless `/connections
start` sets it) or leaves the voice channel is skipped; once every player in a
row has run out of time, any of them can add the next song and the turns resume
from there. Others vote a link Solid (a point for whoever added it) or a Stretch
(worth nothing). The game only adds to the back of the ordinary queue, so
`/play`, `/skip` and the rest still work, and a song added that way can play
between two of the game's. `/connections show` lists it so far and
`/connections end` sums it up. It is kept in memory, and ends when the bot
leaves voice or restarts.

Autoplay (`/autoplay`) is off by default and lasts until the bot restarts. It
picks the next track from the one that just ended: YouTube's own Mix for that
video first (listed through yt-dlp, which playback already needs), then
Deezer's radio for its artist, then [musicatlas](https://musicatlas.ai) when
`MUSICATLAS_API_KEY` and a database are both set. None of them needs Spotify,
and only musicatlas needs a key.

Spotify needs no credentials. It is served by
[sleevenote](https://github.com/cycle-five/sleevenote) rather than the Spotify
Web API — which matters, because Spotify stopped accepting new Web API app
registrations around December 2025, so `SPOTIFY_CLIENT_ID` and
`SPOTIFY_CLIENT_SECRET` are not obtainable for a new self-hoster even if the old
path were still wanted.

What it does need is somewhere to reach sleevenote. `SLEEVENOTE_BASE_URL`
defaults to `http://127.0.0.1:3000`, which is right if you run the service
beside the bot and wrong everywhere else — in Docker Compose, for instance, the
bot's own localhost is not the sleevenote container. Without it a Spotify link
says Spotify support is not set up, and the rest of the bot is unaffected:
searches and YouTube links play as normal.

Spotify is never the audio source, with or without it. sleevenote supplies the
title and artists; the track itself is found on YouTube, so a Spotify link
plays whatever YouTube has. Local files in a playlist cannot be resolved at
all, and podcast episodes are skipped rather than guessed at.

`DATABASE_URL` is the only database variable the bot reads. If you run the
bundled Postgres from `docker-compose-postgres.yml`, `POSTGRES_USER` and
`POSTGRES_PASSWORD` configure *that container* — the official Postgres image
reads them, the bot does not.

Use [.env.example](https://github.com/cycle-five/cracktunes/blob/master/.env.example) as a starting point.

### Prebuilt binaries

No Docker, no Rust toolchain. Each release publishes a static
`x86_64-unknown-linux-gnu` build with an installer script and a `.sha256`
alongside it:

```shell
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/cycle-five/cracktunes/releases/latest/download/cracktunes-installer.sh | sh
```

Or take the tarball directly from the
[latest release](https://github.com/cycle-five/cracktunes/releases/latest) if you
would rather read the script first, or check the `.sha256` before running anything.
`crack-testing` and `crack-voting` ship the same way.

You still need a `.env` with `DISCORD_TOKEN`, and `yt-dlp` on `PATH` for playback.

### Docker

A single image, no database of your own to run:

```shell
docker run -d --env-file .env --restart unless-stopped --name cracktunes ghcr.io/cycle-five/cracktunes:latest
```

Images are published by CI to `ghcr.io/cycle-five/cracktunes`. Tagged releases get
version tags; branch builds get floating ones.

### Docker Compose (the full stack)

Use `scripts/cracktunes.sh` rather than driving `docker compose` directly — it pins
the project name and env file, and refuses on the failure modes that are otherwise
silent (wrong Docker context, database password divergence, missing external volumes,
missing `DISCORD_TOKEN`).

```shell
cp .env.example .env          # then fill it in
./scripts/cracktunes.sh preflight   # verify without changing anything
./scripts/cracktunes.sh up
```

To ship a new version, `deploy` (pull + recreate) rather than `restart` (recreate
only, picks up no new code):

```shell
./scripts/cracktunes.sh deploy
./scripts/cracktunes.sh logs cracktunes
```

`./scripts/cracktunes.sh help` lists everything. See [scripts/README.md](scripts/README.md)
for what the other scripts in that directory are, and which of them are broken.

Age/login-gated YouTube can optionally fall back to a residential proxy; see
[docs/residential-proxy-fallback.md](docs/residential-proxy-fallback.md).

The bot can serve Prometheus metrics; see [docs/metrics.md](docs/metrics.md).

## Development

Make sure you've installed Rust. You can install Rust and its package manager, `cargo` by following the instructions on https://rustup.rs/.
After installing the requirements below, simply run `cargo run`.

### Linux/MacOS **FIXME**

The commands below install a C compiler, GNU autotools and FFmpeg, as well as [yt-dlp](https://github.com/yt-dlp/yt-dlp) through Python's package manager, pip.

#### Linux **FIXME**

```shell
apt install build-essential autoconf automake libtool ffmpeg
pip install -U yt-dlp
```

#### MacOS **FIXME**

```shell
brew install autoconf automake libtool ffmpeg
pip install -U yt-dlp
```

### Windows **FIXME**

You will need to download [FFmpeg](https://ffmpeg.org/download.html), and install [yt-dlp](https://github.com/yt-dlp/yt-dlp) which can be done through Python's package manager, pip.

```shell
pip install -U yt-dlp
```

If you are using Windows Subsystem for Linux (WSL), you should follow the [Linux/MacOS](#linuxmacos) guide, and, in addition to the other required packages, install pkg-config, which you may do by running:

```shell
apt install -y pkg-config
```

## Testing

Tests run with [cargo-nextest](https://nexte.st); doctests, which it skips, run
with `cargo test --doc`:

```shell
cargo nextest run --workspace
cargo test --doc --workspace
```

The database tests, template databases, mutation testing and the rest are in
[docs/testing.md](docs/testing.md). It's recommended that you run the tests
before submitting a Pull Request. Increasing the test coverage is also welcome.

Coverage is measured with [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov),
weekly in CI (`.github/workflows/coverage.yml`). To measure locally, with a
postgres running, use the `cargo llvm-cov nextest` command in `docs/testing.md`.

## Linting

```shell
cargo clippy --all --all-targets -- -D warnings
```

## Build

```shell
cargo +nightly build --profile=release --features crack-osint,crack-bf --workspace --locked
```

## Distribution

```shell
cargo dist init --hosting github
# make change `pr-run-mode = "upload"`
git add .
git commit -am "chore: cargo-dist"
cargo dist build --profile=release --features crack-bf,crack-osint
```

## Release

```shell
git tag vX.X.X
git push --tags

# publish to crates.io (optional)
cargo publish
```

### Building the image locally

```shell
docker build -t cracktunes .
```

Note that `docker-compose.yml` references the published `ghcr.io/cycle-five/cracktunes:master`
image, not a locally built one — so building with the tag above does not change what
`docker compose up` runs. Retag it or edit the compose file if you want your local
build in the stack. Deploying is covered under [Deployment](#deployment) above.

<p align="center">
<sub><sup>Originally forked from <a href="https://github.com/aquelemiguel/parrot">Parrot</a></sup></sub>
<p>
