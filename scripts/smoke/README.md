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

It needs Microcord, with our fix for uploads in slash commands (`MICROCORD_DIR`),
mitmproxy, pasta, socat, node, jq, ffmpeg and numpy, and `short.mp3` and
`song.mp4` in `~/.local/share/cracktunes-smoke/fixtures`. The recordings are kept
beside them and never go in git: they hold the home IP address. It runs by hand
only, not on GitHub.
