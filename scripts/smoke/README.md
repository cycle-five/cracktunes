# Smoke test

One scripted session of about three minutes with the real bot, against a fake
Discord. It is recorded once; later versions must do the same. Why, and what it
leaves out: `docs/superpowers/specs/2027-01-01-smoke-test-design.md`.

```bash
cargo build --release --bin cracktunes
scripts/smoke/smoke.sh replay ~/.cache/cargo-target/release/cracktunes my-change  # no internet
scripts/smoke/smoke.sh live   ~/.cache/cargo-target/release/cracktunes my-change  # the real one
scripts/smoke/smoke.sh record ~/.cache/cargo-target/release/cracktunes v0.67.0    # make this the expected run
```

`SMOKE_SLOW=4` before a replay holds back each answer from YouTube's file servers by
four seconds, to see what the bot does when they are slow. Its differences are expected;
look for `failed`.

It ends with `SAME`, or a list of what changed. A change you meant to make is
accepted by recording again.

It runs by hand only. Nothing on GitHub runs it or waits for it.

## What it needs

- [Microcord](https://github.com/microcord/server), the fake Discord, built from the branch
  `music-bot-fixes` of [our fork](https://github.com/cycle-five/microcord/tree/music-bot-fixes).
  `MICROCORD_BIN` is its binary, `dcb`.
- mitmproxy, pasta, socat, PostgreSQL, node, jq, ffmpeg and numpy.
- `short.mp3` and `song.mp4` in `~/.local/share/cracktunes-smoke/fixtures`.

The recordings are kept beside the fixtures and never go in git: they hold the home
IP address. On another computer, run `record` first.

The branch has three fixes that a bot playing music needs. They are not copied here
because Microcord is AGPL-3.0.

1. Voice: before version 8, a binary message has no sequence number in front of its
   opcode. Without this, encrypted voice never starts.
2. Gateway: a bot gets `GUILD_CREATE` for each of its servers after `READY`.
3. Interactions: an uploaded option carries the stored attachment's id, the same in the
   option and in `resolved`. Without this, `/playfile` cannot find its file.
