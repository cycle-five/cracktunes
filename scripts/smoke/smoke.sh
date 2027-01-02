#!/usr/bin/env bash
# One scripted session with the bot, against a fake Discord: see
# docs/superpowers/specs/2027-01-01-smoke-test-design.md.
#   smoke.sh record <bot binary> <name>   real internet; becomes the expected run
#   smoke.sh replay <bot binary> <name>   the recorded internet; compared with it
#   smoke.sh live   <bot binary> <name>   real internet; compared with it
# Needs Microcord (MICROCORD_DIR), mitmproxy, pasta, socat, node, jq and ffmpeg.
set -euo pipefail
here=$(realpath "$(dirname "$0")"); repo=$(realpath "$here/../..")
mode=$1 bot=$(realpath "$2") name=$3
[[ $mode == record || $mode == replay || $mode == live ]] || { echo "unknown mode $mode" >&2; exit 2; }
export SMOKE=${SMOKE_DIR:-$HOME/.local/share/cracktunes-smoke} HOST_UID=$UID
microcord=${MICROCORD_DIR:-$HOME/projects/sunbird-tools/.tools/microcord}
out=$SMOKE/runs/$name; work=$(mktemp -d); group=
mkdir -p -m 700 "$SMOKE"; rm -rf "$out"; mkdir -p "$out"
for f in short.mp3 song.mp4; do [[ -e $SMOKE/fixtures/$f ]] || { echo "missing $SMOKE/fixtures/$f" >&2; exit 2; }; done

finish() {
  if [[ -n $group ]]; then
    pkill -INT -g "$group" -x cracktunes || pkill -INT -g "$group" -f "$bot" || true
    sleep 2; pkill -TERM -g "$group" mitmdump || true
    sleep 2; pkill -KILL -g "$group" || true
  fi
  "$microcord/local.sh" stop || true
  rm -rf "$work"
}
trap finish EXIT

(cd "$here/ear" && cargo build -q)
EAR=$(cd "$here/ear" && cargo metadata --format-version 1 --no-deps | jq -r .target_directory)/debug/smoke-ear
export EAR

if [[ ! -e $SMOKE/mitm/mitmproxy-ca.pem ]]; then
  mitmdump -q --listen-host 127.0.0.1 -p 8899 --set confdir="$SMOKE/mitm" & first=$!
  until [[ -s $SMOKE/mitm/mitmproxy-ca-cert.pem ]]; do sleep 0.2; done
  kill $first
fi
grep -h ^nameserver /etc/resolv.conf /run/systemd/resolve/resolv.conf >"$work/resolv.host" 2>/dev/null || true

DCB__VOICE__ENDPOINTS='["voice.discord.gg:443"]' DCB__CDN__PUBLIC_URL=https://cdn.discordapp.com "$microcord/local.sh" start >/dev/null
node "$here/setup.mjs" "$work/setup.json"
db="postgres://dcb@localhost/cracktunes?host=/tmp/dcb-$UID"
createdb -h "/tmp/dcb-$UID" -U dcb cracktunes
for f in "$repo"/migrations/*.sql; do [[ $f == *.down.sql ]] || psql -qX -v ON_ERROR_STOP=1 "$db" -f "$f" >/dev/null 2>"$out/migrate.log" || { cat "$out/migrate.log"; exit 1; }; done

set -m # a process group of its own, to stop all of it
pasta --config-net -t none -u none -T 8080,8081,8082,8083 -U 50000 -- \
  unshare --mount bash "$here/inside.sh" "$work" "$out" "$mode" "$bot" >"$out/bot.log" 2>&1 </dev/null & group=$!
set +m
for _ in $(seq 60); do grep -qs 'is connected' "$out/bot.log" && break; sleep 0.5; done
grep -q 'is connected' "$out/bot.log" || { tail -5 "$out/bot.log"; exit 1; }
for _ in $(seq 40); do [[ -s $out/heard.start ]] && break; sleep 0.5; done
[[ -s $out/heard.start ]] || { echo 'the ear is not listening:'; cat "$out/ear.log"; exit 1; }
sleep 2

node "$here/user.mjs" "$work/setup.json" "$SMOKE/fixtures" "$out/log.jsonl"
trap - EXIT; finish

if [[ $mode == record ]]; then
  # The expected run is a replay of this one: the real internet is slower, and
  # the bot's answers come in another order for it.
  rm -rf "$SMOKE/expected"; mkdir "$SMOKE/expected"
  cp "$out/traffic.flows" "$out/traffic.txt" "$SMOKE/expected/"
  "$0" replay "$bot" "$name-expected" || true
  cp "$SMOKE/runs/$name-expected"/{log.jsonl,heard.s16,heard.start,traffic.txt} "$SMOKE/expected/"
  echo "$name" >"$SMOKE/expected/name"
  echo "recorded: later runs are compared with this one"
elif [[ -e $SMOKE/expected/log.jsonl ]]; then
  python3 "$here/compare.py" "$SMOKE/expected" "$out"
fi
