# Smoke test: record what the bot does, compare later versions with it

**Why.** Every release has needed the owner to play songs in a real server and
listen. This does that part: one scripted session of about four minutes, run
against a fake Discord. What the bot did is recorded. A later version has to do
the same. The recording is not claimed to be *right*: a difference is a red
flag, and a person decides whether the code or the recording is at fault.

**Goal now:** compare v0.67.0 (symphonia 0.6, reqwest 0.13) with v0.66.1.

**Not goals:** running on GitHub or gating anything there, judging whether the recorded
behaviour is good, and every command.

## How

One script for every mode. Only the network differs (the owner's choice, over
separate fixed and live tests):

| Mode | The internet is | Saves |
|---|---|---|
| `record` | real | the traffic, and the run as the expected one |
| `replay` | the saved traffic, and nothing else | a run to compare |
| `live` | real | a run to compare |

- **Discord** is Microcord, started empty for each run. The bot is the real
  binary, unchanged: a hosts file and a certificate send it there.
- **The internet** goes through mitmproxy.
- **The person** is `user.mjs`: it runs slash commands and logs every reply.
- **The ear** is a second bot in the voice channel that writes down the sound.

Compared: what the bot said, what it asked the internet for, and what was heard
between one command and the next.

Everything recorded stays in `~/.local/share/cracktunes-smoke`, never in git:
YouTube's links hold the home IP address. The songs are the owner's own.

## Limits

- CrackCoin, top.gg and other clients that trust only built-in certificates
  cannot be replayed, and are not used.
- Spotify links (sleevenote), games and the dashboard are not covered.
- A new yt-dlp may ask YouTube for other things: record again when it changes.

## Approaches considered

- **Fixed tests for PRs and live tests for releases:** two sets to keep up.
- **Faking yt-dlp:** simpler, but skips the part that breaks most. Recording its
  traffic turned out to work, so this was not needed.

## First result (2027-01-01)

v0.66.1 against its own recording: the same. v0.67.0: `/seek` in a YouTube song
failed and ended it, because symphonia 0.6.1 jumps in WebM streams that only go
forward. Fixed in the songbird fork (`f265e2ed`), after which v0.67.0 matched
v0.66.1 in everything heard and said.

v0.66.1 was built with two extra dependencies so that it trusts the recorder's
certificate (`tokio-tungstenite` 0.26 and `reqwest` 0.12, both with
`rustls-tls-native-roots`). v0.67.0 and later need nothing.
