#!/usr/bin/env bash
# test-make-zone.sh - the zone in the server download works as shipped.
#
#   release/test-make-zone.sh --server PATH --client DIR
#
# Writes the zone with make-zone.sh, checks what is in it, then starts the
# server on it the way the start scripts do (`oss-server --zone zone`, from
# the folder the download unpacks to) and asks it for a ping on 5001.
# Uses ports 5000/5001 on loopback, as the download does.
set -euo pipefail

die() { printf 'test-make-zone: FAIL: %s\n' "$*" >&2; exit 1; }
ok() { printf 'test-make-zone: ok: %s\n' "$*"; }

here=$(cd "$(dirname "$0")" && pwd)
server=
client=
while [ $# -gt 0 ]; do
	case $1 in
	--server) server=${2:?}; shift ;;
	--client) client=${2:?}; shift ;;
	*) die "unknown argument $1" ;;
	esac
	shift
done
[ -n "$server" ] && [ -n "$client" ] || die "usage: --server PATH --client DIR"
server=$(cd "$(dirname "$server")" && pwd)/$(basename "$server")

work=$(mktemp -d)
pid=
# Stops the zone, then removes the work folder. The zone may still be writing
# in its folder as it stops, so wait for it to exit first (killing it harder
# after ten seconds, so this can't hang). The script keeps its own exit
# status: a folder that won't go is a warning, not a failed run.
cleanup() {
	local rc=$?
	if [ -n "$pid" ]; then
		kill "$pid" 2>/dev/null || true
		for _ in $(seq 50); do
			kill -0 "$pid" 2>/dev/null || break
			sleep 0.2
		done
		kill -9 "$pid" 2>/dev/null || true
		wait "$pid" 2>/dev/null || true
	fi
	rm -rf "$work" || printf 'test-make-zone: warning: could not remove %s\n' "$work" >&2
	exit "$rc"
}
trap cleanup EXIT

# Refuses to write over a folder.
mkdir "$work/exists"
if bash "$here/make-zone.sh" --server "$server" --client "$client" "$work/exists" >/dev/null 2>&1; then
	die "make-zone wrote into an existing folder"
fi
ok "refuses an existing folder"

# Refuses a list that names a pack the checkout does not have.
printf 'packs/no-such-pack.zip offer\n' >"$work/bad.txt"
if bash "$here/make-zone.sh" --server "$server" --client "$client" --list "$work/bad.txt" "$work/bad" >/dev/null 2>&1; then
	die "make-zone accepted a missing pack"
fi
[ ! -e "$work/bad" ] || die "make-zone left a half-written zone for a bad list"
ok "refuses a missing pack, writing nothing"

bash "$here/make-zone.sh" --server "$server" --client "$client" "$work/dl/zone" >"$work/make.log"
conf=$work/dl/zone/conf/global.conf

bash "$here/../deploy/test-zone/open-zone.sh" --check "$work/dl/zone" >/dev/null || die "the zone is not open"
ok "open zone"
grep -qx 'Port = 5000' "$conf" || die "game port is not 5000"
ok "port 5000"
! grep -qx 'webstatus' "$work/dl/zone/conf/modules.conf" || die "webstatus is loaded"
! grep -qE '^(Listen|ChatBridge) = ' <(sed -n '/^\[ *WebStatus/,/^\[/p' "$conf") || die "webstatus keys are set"
ok "no webstatus"

offered=
spare=
while read -r path role; do
	case $path in '' | '#'*) continue ;; esac
	manifest=$(unzip -p "$client/$path" manifest.toml)
	id=$(printf '%s\n' "$manifest" | sed -n 's/^pack_id = "\(.*\)"$/\1/p')
	ver=$(printf '%s\n' "$manifest" | sed -n 's/^version = "\(.*\)"$/\1/p')
	[ -f "$work/dl/zone/packs/$id-$ver.zip" ] || die "packs/$id-$ver.zip missing"
	optional=$(sed -n 's/^Optional = //p' "$conf")
	case "$role" in
	offer)
		case ", $optional," in *", $id $ver,"*) ;; *) die "$id is not offered (Optional = $optional)" ;; esac
		offered="$offered $id" ;;
	spare)
		case ", $optional," in *", $id $ver,"*) die "$id is offered but listed as spare" ;; esac
		grep -q "^;;.*$id $ver" "$conf" || die "spare $id is not listed in global.conf"
		spare="$spare $id" ;;
	esac
done <"$here/zone-packs.txt"
ok "offers$offered"
ok "spare, listed:$spare"
case " $offered " in *" foundation.voice-menu "*)
	grep -qx 'Packs = foundation.voice-menu' "$conf" || die "[VoiceMenu] Packs not set" ;;
esac
ok "voice menu served"

# Run it as the start scripts do, from the unpacked folder.
cp "$server" "$work/dl/"
(cd "$work/dl" && exec "./$(basename "$server")" --zone zone >"$work/server.log" 2>&1) &
pid=$!
python3 -I "$here/../tools/zone-ping.py" 127.0.0.1 5001 --wait 30 || {
	cat "$work/server.log" >&2
	die "the zone did not answer a ping on 5001"
}
ok "the zone answers on 5001"
grep -q 'listening' "$work/server.log" || die "no listening line in the log"
if grep -qiE 'zone password|ZonePassword' "$work/server.log"; then
	cat "$work/server.log" >&2
	die "the server made a zone password; the download promises an open zone"
fi
ok "no zone password made"
for id in $offered; do
	grep -q "$id" "$work/server.log" || { cat "$work/server.log" >&2; die "the log does not mention $id"; }
done
ok "the log names every offered pack"
echo "test-make-zone: all passed"
