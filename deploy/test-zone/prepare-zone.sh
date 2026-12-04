#!/usr/bin/env bash
# prepare-zone.sh - write the test zone: oss-server's bundled zone, on its own
# port, offering the example packs, with the Open SubSpace extensions on.
#
#   deploy/test-zone/prepare-zone.sh [options] <zone-dir>
#
#   --server PATH   the oss-server binary   (default: oss-server on PATH)
#   --packs DIR     a folder of pack zips to offer, e.g. oss-client's examples/
#                   (each <name>.zip with a manifest.toml inside; all optional)
#   --port N        the game port           (default 5400; N+1 answers pings)
#   --name TEXT     the zone's name         (default "Open SubSpace test zone")
#
# It refuses a <zone-dir> that already holds a zone (conf/global.conf), so it
# never overwrites a running zone's settings, passwords or data: to re-make
# one, move the old directory aside first. It needs unzip.
#
# What it changes in the bundled zone, all in conf/global.conf (logins stay as
# the bundled zone has them: on its first start the zone makes one zone
# password, logs it and keeps it in conf/passwd.conf; see docs/test-zone.md):
#   [Listen] Port              the game port
#   [Directory] Name           the zone's name (it announces itself to no directory)
#   [Packs] Directory/Optional every zip in --packs, offered, none required
#   [Extensions]               PositionsExt, PositionDelay, PositionRateRecipients,
#                              MaxDatagram and Compress, written out at their defaults
set -euo pipefail

usage() { sed -n '2,/^set -euo/p' "$0" | sed -e '$d' -e 's/^# \{0,1\}//'; }
die() { printf 'prepare-zone: %s\n' "$*" >&2; exit 1; }

server=oss-server
packs=
port=5400
name="Open SubSpace test zone"
zone=
while [ $# -gt 0 ]; do
	case $1 in
	--server) server=${2:?--server needs a path}; shift ;;
	--packs) packs=${2:?--packs needs a folder}; shift ;;
	--port) port=${2:?--port needs a number}; shift ;;
	--name) name=${2:?--name needs a text}; shift ;;
	-h | --help) usage; exit 0 ;;
	-*) die "unknown option $1 (see --help)" ;;
	*) [ -z "$zone" ] || die "one zone directory only"; zone=$1 ;;
	esac
	shift
done
[ -n "$zone" ] || die "which directory? (see --help)"
case $port in
'' | *[!0-9]*) die "--port: expected a number, not $port" ;;
esac
[ "$port" -ge 1024 ] && [ "$port" -le 65534 ] || die "--port: 1024 to 65534"
case $name in *[\;\[\]]*) die "--name: no ; [ or ] (they mean something in a .conf file)" ;; esac
command -v "$server" >/dev/null 2>&1 || [ -x "$server" ] || die "no oss-server at $server (use --server)"
[ -e "$zone/conf/global.conf" ] && die "$zone already holds a zone; move it aside to make a new one"

offered=
if [ -n "$packs" ]; then
	[ -d "$packs" ] || die "--packs: no folder $packs"
	command -v unzip >/dev/null || die "--packs needs unzip"
fi

"$server" --init-zone "$zone" >/dev/null
conf=$zone/conf/global.conf
[ -f "$conf" ] || die "oss-server --init-zone wrote no $conf"

if [ -n "$packs" ]; then
	mkdir -p "$zone/packs"
	for zip in "$packs"/*.zip; do
		[ -e "$zip" ] || continue
		manifest=$(unzip -p "$zip" manifest.toml 2>/dev/null) || die "$zip has no manifest.toml"
		id=$(printf '%s\n' "$manifest" | sed -n 's/^pack_id = "\([a-z0-9.-]*\)"$/\1/p')
		ver=$(printf '%s\n' "$manifest" | sed -n 's/^version = "\([0-9]*\.[0-9]*\.[0-9]*\)"$/\1/p')
		[ -n "$id" ] && [ -n "$ver" ] || die "no pack_id or version in $zip's manifest.toml"
		# The zone reads <pack id>-<version>.zip from its Directory.
		cp "$zip" "$zone/packs/$id-$ver.zip"
		offered="${offered:+$offered, }$id $ver"
	done
	[ -n "$offered" ] || die "no .zip in $packs"
fi

# set_key <file> <section> <key> <value>: replaces "Key = ..." or its commented
# "; Key = ..." line in the section, or adds the key at the section's end.
set_key() {
	local conf=$1 section=$2 key=$3 value=$4 tmp
	tmp=$(mktemp)
	awk -v section="$section" -v key="$key" -v value="$value" '
		function flush() { if (in_section && !done) { print key " = " value; done = 1 } }
		/^\[/ {
			flush()
			s = $0; gsub(/^\[[ \t]*|[ \t]*\].*$/, "", s)
			in_section = (tolower(s) == tolower(section)); print; next
		}
		in_section && !done && $0 ~ "^;?[ \t]*" key "[ \t]*=" { print key " = " value; done = 1; next }
		{ print }
		END {
			flush()
			if (!done) { print ""; print "[" section "]"; print key " = " value }
		}' "$conf" >"$tmp"
	mv "$tmp" "$conf"
	grep -q "^$key = $value\$" "$conf" || die "could not set $section:$key in $conf"
}

set_key "$conf" Listen Port "$port"
set_key "$conf" Directory Name "$name"
if [ -n "$offered" ]; then
	set_key "$conf" Packs Directory packs
	set_key "$conf" Packs Optional "$offered"
fi
# The extensions, at the defaults oss-server already uses, written out so the
# operator sees them and can turn one off.
set_key "$conf" Extensions PositionsExt 1
set_key "$conf" Extensions PositionDelay 5
set_key "$conf" Extensions PositionRateRecipients 32
set_key "$conf" Extensions MaxDatagram 1200
set_key "$conf" Extensions Compress 1

echo "prepare-zone: wrote $zone (game port $port, ping $((port + 1)))"
[ -z "$offered" ] || echo "prepare-zone: offers $offered"
