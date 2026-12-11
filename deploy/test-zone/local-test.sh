#!/usr/bin/env bash
# local-test.sh - the whole test zone on this machine: the zone, the browser
# gateway, the browser page and a bot, so the kit can be tried before a deploy.
#
#   deploy/test-zone/local-test.sh --packs DIR [options] [workdir]
#
#   --packs DIR     the pack zips to offer (oss-client's examples/)
#   --server PATH   oss-server              (default: target/release/oss-server)
#   --bot PATH      oss-bot, from oss-client (default: none, no bot check)
#   --seconds N     check and stop after N seconds (default: run until Ctrl-C)
#   --port N        the zone's game port    (default 5400)
#   --ship-visual V passed to prepare-zone.sh (see its --help); may be repeated
#   --open          an open zone (prepare-zone.sh --open): any new name, any
#                   password, kept from then on; no zone password
#   --offer-feature-packs
#                   passed to prepare-zone.sh: offer the official features'
#                   packs zone-wide too
#   workdir         where the zone, page, certificate and logs go
#                   (default $TMPDIR/oss-test-zone, the zone made afresh each run)
#
# It runs:
#   - the zone, from prepare-zone.sh, on 127.0.0.1:<port>;
#   - gateway/gateway.py on UDP 127.0.0.1:4543 with a self-signed certificate
#     (a venv with aioquic is made in the work directory on the first run);
#   - the browser page (fetch-play.sh) on http://localhost:8000/play/, its
#     config.json pointed at the zone and the gateway, with the certificate's hash;
#   - with --bot, oss-bot: it must log in, reach the arena and get every pack.
# Then open http://localhost:8000/play/ in a browser with WebGPU and
# WebTransport (desktop Chrome or Edge), and connect a desktop client with
#   oss-client --server 127.0.0.1:<port> --name <name> --password <zone password>
# The zone password is the one the zone made on its first start; this prints it.
# With --open there is none: a new name logs in with any password and keeps it.
set -euo pipefail

usage() { sed -n '2,/^set -euo/p' "$0" | sed -e '$d' -e 's/^# \{0,1\}//'; }
die() { printf 'local-test: FAIL: %s\n' "$*" >&2; exit 1; }
say() { printf '== %s\n' "$*"; }

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
server=${CARGO_TARGET_DIR:-$repo/target}/release/oss-server
bot=
packs=
seconds=
port=5400
gw_port=4543
web_port=8000
work=
visuals=()
open_arg=()
feat_arg=()
while [ $# -gt 0 ]; do
	case $1 in
	--packs) packs=${2:?--packs needs a folder}; shift ;;
	--server) server=${2:?--server needs a path}; shift ;;
	--bot) bot=${2:?--bot needs a path}; shift ;;
	--seconds) seconds=${2:?--seconds needs a number}; shift ;;
	--port) port=${2:?--port needs a number}; shift ;;
	--ship-visual) visuals+=(--ship-visual "${2:?--ship-visual needs a value}"); shift ;;
	--open) open_arg=(--open) ;;
	--offer-feature-packs) feat_arg=(--offer-feature-packs) ;;
	-h | --help) usage; exit 0 ;;
	-*) die "unknown option $1 (see --help)" ;;
	*) work=$1 ;;
	esac
	shift
done
[ -n "$packs" ] || die "--packs is required (oss-client's examples/)"
[ -x "$server" ] || die "no oss-server at $server (cargo build --release, or --server)"
[ -z "$bot" ] || [ -x "$bot" ] || die "no oss-bot at $bot"
work=${work:-${TMPDIR:-/tmp}/oss-test-zone}
mkdir -p "$work"
work=$(cd "$work" && pwd)

pids=()
cleanup() {
	for p in "${pids[@]+"${pids[@]}"}"; do kill "$p" 2>/dev/null || true; done
	for p in "${pids[@]+"${pids[@]}"}"; do wait "$p" 2>/dev/null || true; done
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# wait_for <log> <text> <what> <pid>
wait_for() {
	for _ in $(seq 1 150); do
		grep -qi -- "$2" "$1" 2>/dev/null && return 0
		kill -0 "$4" 2>/dev/null || die "$3 stopped at start (see $1)"
		sleep 0.1
	done
	die "$3 did not start in 15 s (see $1)"
}

say "zone on 127.0.0.1:$port (in $work/zone)"
rm -rf "$work/zone"
"$here/prepare-zone.sh" --server "$server" --packs "$packs" --port "$port" \
	"${visuals[@]+"${visuals[@]}"}" "${open_arg[@]+"${open_arg[@]}"}" \
	"${feat_arg[@]+"${feat_arg[@]}"}" "$work/zone"
"$server" --zone "$work/zone" --bind "127.0.0.1:$port" >"$work/zone.log" 2>&1 &
zone_pid=$!
pids+=("$zone_pid")
wait_for "$work/zone.log" "listening" "the zone" "$zone_pid"
# The zone made its zone password at start and keeps it in conf/passwd.conf;
# an open zone has none, and the bot registers its name with a password of its own.
password=$(sed -n 's/^\(General:\)\{0,1\}ZonePassword *= *//p' "$work/zone/conf/passwd.conf" | tail -n 1)
if [ ${#open_arg[@]} -gt 0 ]; then
	[ -z "$password" ] || die "--open, but the zone made a zone password (see $work/zone/conf/passwd.conf)"
	password=kit-bot
	logins="Any new name, with any password (the zone keeps it for that name):"
	login_pw="<your password>"
else
	[ -n "$password" ] || die "no zone password in $work/zone/conf/passwd.conf (see $work/zone.log)"
	logins="Any name, with the zone password $password:"
	login_pw=$password
fi

say "gateway on UDP 127.0.0.1:$gw_port"
venv=$work/venv
if [ ! -x "$venv/bin/python" ]; then
	python3 -m venv "$venv"
	"$venv/bin/pip" install -q -r "$here/gateway/requirements.txt"
fi
"$venv/bin/python" -u "$here/gateway/gateway.py" --zone "127.0.0.1:$port" --port "$gw_port" \
	--origin "http://localhost:$web_port" --self-signed "$work/cert" >"$work/gateway.log" 2>&1 &
gw_pid=$!
pids+=("$gw_pid")
wait_for "$work/gateway.log" "listening on UDP" "the gateway" "$gw_pid"
hash=$(grep -E '^[0-9a-f]{64}$' "$work/gateway.log" | tail -n 1)
[ -n "$hash" ] || die "the gateway printed no certificate hash (see $work/gateway.log)"

say "browser page on http://localhost:$web_port/play/"
[ -f "$work/web/play/index.html" ] || "$here/fetch-play.sh" "$work/web/play"
cat >"$work/web/play/config.json" <<EOF
{
  "name": "Open SubSpace test zone (local)",
  "blurb": "The test zone kit, on this machine.",
  "zone": "127.0.0.1:$port",
  "gateway": "https://127.0.0.1:$gw_port/play/transport",
  "certHash": "$hash",
  "security": "vie",
  "checksum": "auto",
  "arena": "",
  "links": { "register": "", "forgot": "", "website": "" },
  "logUrl": ""
}
EOF
python3 -m http.server "$web_port" --bind 127.0.0.1 --directory "$work/web" >"$work/web.log" 2>&1 &
web_pid=$!
pids+=("$web_pid")
sleep 1
kill -0 "$web_pid" 2>/dev/null || die "the web server stopped (see $work/web.log; is port $web_port free?)"

if [ -n "$bot" ]; then
	say "oss-bot: login, arena, packs"
	"$bot" --server "127.0.0.1:$port" --name "Kit Bot" --password "$password" --ship 1 --fly -v \
		--pack-cache "$work/bot-packs" --duration 20 >"$work/bot.log" 2>&1 || true
	grep -q "in the arena" "$work/bot.log" || die "the bot never reached the arena (see $work/bot.log)"
	for zip in "$packs"/*.zip; do
		id=$(unzip -p "$zip" manifest.toml | sed -n 's/^pack_id = "\(.*\)"$/\1/p')
		grep -q "pack $id [0-9.]* ready" "$work/bot.log" || die "the bot did not get $id (see $work/bot.log)"
	done
	echo "the bot reached the arena and got every pack"
fi

cat <<EOF

The test zone is up (logs in $work). $logins
  desktop   oss-client --server 127.0.0.1:$port --name <name> --password $login_pw
  browser   http://localhost:$web_port/play/   (desktop Chrome or Edge)
EOF
if [ -n "$seconds" ]; then
	sleep "$seconds"
	kill -0 "$zone_pid" 2>/dev/null || die "the zone stopped (see $work/zone.log)"
	kill -0 "$gw_pid" 2>/dev/null || die "the gateway stopped (see $work/gateway.log)"
	if grep -q "panicked" "$work/zone.log"; then die "the zone panicked (see $work/zone.log)"; fi
	say "zone, gateway and page stayed up for $seconds s"
else
	echo "Ctrl-C stops all of it."
	wait "$zone_pid"
fi
