#!/usr/bin/env bash
# Runs the proxy and the bot where Discord's names lead to this machine. Started
# by smoke.sh, in namespaces of its own. inside.sh <work dir> <run dir> <mode> <bot>
set -euo pipefail
work=$1 out=$2 mode=$3 bot=$4
here=$(realpath "$(dirname "$0")")
cd "$work"
printf '%s\n' '127.0.0.1 localhost discord.com' '127.0.0.3 cdn.discordapp.com media.discordapp.net' '127.0.0.4 voice.discord.gg' >hosts
if [ "$mode" = replay ]; then
  # No way out at all. The bot refuses a link whose host has no public address,
  # so the recorded hosts get one; the proxy is asked by name, and answers.
  ip route flush default
  cut -d' ' -f2 "$SMOKE/expected/traffic.txt" | sort -u | sed 's/^/1.1.1.1 /' >>hosts
fi
mount --bind hosts /etc/hosts
# Without DNS nothing but those names resolves: a replay cannot reach the internet.
[ "$mode" = replay ] && dns='' || dns=' dns'
sed "s/^hosts:.*/hosts: files$dns/" /etc/nsswitch.conf >nsswitch
mount --bind nsswitch /etc/nsswitch.conf
[ ! -d /run/systemd/resolve ] || mount -t tmpfs tmpfs /run/systemd/resolve
awk '/^nameserver/ && $2 !~ /^127/' "$work/resolv.host" >resolv
target=$(readlink -f /etc/resolv.conf || true)
mkdir -p "$(dirname "$target")"; [ -e "$target" ] || : >"$target"
mount --bind resolv "$target"
echo 0 >/proc/sys/net/ipv4/ip_unprivileged_port_start

openssl req -newkey rsa:2048 -nodes -subj /CN=discord.com -keyout leaf.key -out leaf.csr 2>/dev/null
echo 'subjectAltName=DNS:discord.com,DNS:*.discord.gg,DNS:*.discordapp.com,DNS:*.discordapp.net' >names
openssl x509 -req -in leaf.csr -CA "$SMOKE/mitm/mitmproxy-ca.pem" -CAkey "$SMOKE/mitm/mitmproxy-ca.pem" -CAcreateserial -CAserial serial -days 7 -extfile names -out leaf.pem 2>/dev/null
cat /etc/ssl/certs/ca-certificates.crt "$SMOKE/mitm/mitmproxy-ca-cert.pem" >bundle.pem
for n in 1 3 4; do # the API, the CDN and voice
  socat "OPENSSL-LISTEN:443,bind=127.0.0.$n,fork,reuseaddr,cert=leaf.pem,key=leaf.key,verify=0" "TCP:127.0.0.1:$((8079 + n))" 2>/dev/null &
done

save=()
[ "$mode" != record ] || save=(-w "$out/traffic.flows")
[ "$mode" != replay ] || export REPLAY="$SMOKE/expected/traffic.flows"
TRAFFIC="$out/traffic.txt" mitmdump -q --listen-host 127.0.0.1 -p 8899 --set confdir="$SMOKE/mitm" --set connection_strategy=lazy -s "$here/traffic.py" "${save[@]}" >"$out/proxy.log" 2>&1 &
until (echo >/dev/tcp/127.0.0.1/8899) 2>/dev/null; do sleep 0.2; done

# yt-dlp brings its own list of certificates unless told not to.
mkdir -p home/.config/yt-dlp bot
echo '--compat-options no-certifi' >home/.config/yt-dlp/config
get() { jq -r "$1" "$work/setup.json"; }
EAR_TOKEN=$(get .ear) SSL_CERT_FILE="$work/bundle.pem" "$EAR" "$(get .a.id)" "$(get .a.voice)" "$out/heard.s16" >"$out/heard.start" 2>"$out/ear.log" &
cd bot
exec env -i PATH="$PATH" HOME="$work/home" LANG=C.UTF-8 RUST_LOG=info \
  SSL_CERT_FILE="$work/bundle.pem" HTTPS_PROXY=http://127.0.0.1:8899 HTTP_PROXY=http://127.0.0.1:8899 \
  NO_PROXY=localhost,127.0.0.1,discord.com,discordapp.com,discordapp.net,voice.discord.gg \
  DISCORD_TOKEN="$(get .bot)" DATABASE_URL="postgres://dcb@localhost/cracktunes?host=/tmp/dcb-$HOST_UID" "$bot"
