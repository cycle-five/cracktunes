#!/usr/bin/env bash
# A throwaway Microcord for bots, voice included, that only this machine can reach.
#   microcord.sh start | stop | status
# API :8080, gateway :8081, CDN :8082, voice :8083, audio on UDP :50000, all on
# 127.0.0.1. Every start is a new, empty server. MICROCORD_BIN is its binary, `dcb`.
set -euo pipefail
bin=${MICROCORD_BIN:-$HOME/projects/sunbird-tools/.tools/microcord/target/debug/dcb}
run=${SMOKE_DIR:-$HOME/.local/share/cracktunes-smoke}/microcord; pid=$run/dcb.pid
stop() {
  [[ ! -f $pid ]] || kill "$(<"$pid")" 2>/dev/null || true
  [[ ! -f $run/pg/postmaster.pid ]] || pg_ctl -D "$run/pg" -m immediate stop >/dev/null || true
  rm -rf "$run"
}
case ${1:-} in
start)
  [[ -x $bin ]] || { echo "no Microcord at $bin: set MICROCORD_BIN" >&2; exit 2; }
  stop; mkdir -p -m 700 "$run" "/tmp/dcb-$UID"
  initdb -D "$run/pg" -U dcb -A trust --no-sync --locale=C -E UTF8 >/dev/null
  pg_ctl -D "$run/pg" -w -l "$run/pg.log" -o "-F -k /tmp/dcb-$UID -h ''" start >/dev/null
  cat >"$run/dcb.toml" <<T
roles = ["api", "gateway", "cdn", "voice"]
[api]
bind = "127.0.0.1:8080"
public_url = "http://127.0.0.1:8080"
[gateway]
bind = "127.0.0.1:8081"
public_url = "ws://127.0.0.1:8081"
[cdn]
bind = "127.0.0.1:8082"
public_url = "http://127.0.0.1:8082"
local_path = "$run/files"
[voice]
bind = "127.0.0.1:8083"
endpoints = ["127.0.0.1:8083"]
udp_bind = "127.0.0.1:50000"
udp_public_ip = "127.0.0.1"
[database]
url = "postgres://dcb@localhost/postgres?host=/tmp/dcb-$UID"
[rate_limits]
enabled = false
[embeds]
enabled = false
[mail]
verify_on_register = false
T
  RUST_LOG=${RUST_LOG:-dcb=info} setsid "$bin" --config "$run/dcb.toml" >"$run/dcb.log" 2>&1 </dev/null &
  echo $! >"$pid"
  for _ in {1..200}; do
    curl -fs http://127.0.0.1:8080/readyz >/dev/null && { echo "Microcord is up at http://127.0.0.1:8080"; exit; }
    kill -0 "$(<"$pid")" 2>/dev/null || break; sleep .1
  done
  tail -20 "$run/dcb.log" >&2; exit 1 ;;
stop) stop; echo stopped ;;
status) curl -fs http://127.0.0.1:8080/readyz >/dev/null && echo up || echo down ;;
*) sed -n 2,6p "$0"; exit 2 ;;
esac
