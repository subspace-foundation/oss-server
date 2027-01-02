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
#   --ship-visual "SHIP RADIUS [PACK:SHEET]"
#                   give a ship a radius in pixels (1-1024) and, optionally, a
#                   ship sheet from an offered pack, in the default arena; for
#                   example "Javelin 28 example.big-ship:1". May be repeated.
#   --open          an open zone: any new name logs in, and the password it
#                   first uses becomes its own (open-zone.sh; RegisterUnknown)
#   --offer-feature-packs
#                   offer zone-wide the packs that the Foundation's official
#                   features ship too (left out by default; see below)
#
# It refuses a <zone-dir> that already holds a zone (conf/global.conf), so it
# never overwrites a running zone's settings, passwords or data: to re-make
# one, move the old directory aside first. It needs unzip.
#
# What it changes in the bundled zone, all in conf/global.conf (logins stay as
# the bundled zone has them unless --open: on its first start the zone makes
# one zone password, logs it and keeps it in conf/passwd.conf; see
# docs/test-zone.md):
#   [Listen] Port              the game port
#   [Directory] Name           the zone's name (it announces itself to no directory)
#   [Packs] Directory/Optional every zip in --packs, offered, none required, except
#                              the packs an official feature ships (FEATURE_PACKS):
#                              offered zone-wide they would clash with the feature's
#                              own version (pack_conflict, oss-server#265), so they are
#                              left out unless --offer-feature-packs
#   [Extensions]               PositionsExt, PositionDelay, PositionRateRecipients,
#                              MaxDatagram and Compress, written out at their defaults
#   [WebStatus] Listen         127.0.0.1:5480, the address the kit's Caddyfile serves
#                              at /play/api/ (and webstatus in conf/modules.conf)
#   [WebStatus] ChatBridge     1: the page can talk through /play/api/chat/ws, from
#                              its own host only
#   [Arenas] OwnerWrites       settings, scripts, timers: owners (and staff) change
#                              their arenas' settings, scripts and timers from a site
#   [Arenas] OwnerScripts      on: owner scripts run (?ownerscripts off stops them
#                              until a restart; set this to off to keep them off)
#   [Arenas] OwnerSettings     all: every setting that is not locked, with a few typed
#                              entries first: Ship1:InitialSpeed, Flag:FlagDropOnDeath,
#                              Soccer:Mode
# and it loads the arenaown module (in conf/modules.conf), which owner settings,
# scripts and timers need;
# and, with --ship-visual, in arenas/(default)/arena.conf:
#   [ShipVisual] <Ship>Radius/<Ship>Sheet, and [<Ship>] Radius when 255 or less
set -euo pipefail

usage() { sed -n '2,/^set -euo/p' "$0" | sed -e '$d' -e 's/^# \{0,1\}//'; }
die() { printf 'prepare-zone: %s\n' "$*" >&2; exit 1; }

server=oss-server
packs=
port=5400
name="Open SubSpace test zone"
zone=
visuals=()
open=0
offer_feature_packs=0
# The packs the Foundation's official features ship, each at its own pinned
# version: Capture the flag, Hold the base, Escort, Time trial, the round HUD.
FEATURE_PACKS=" foundation.ctf-hud foundation.hold-base-hud foundation.escort-hud foundation.round-hud foundation.time-trial "
while [ $# -gt 0 ]; do
	case $1 in
	--server) server=${2:?--server needs a path}; shift ;;
	--packs) packs=${2:?--packs needs a folder}; shift ;;
	--port) port=${2:?--port needs a number}; shift ;;
	--name) name=${2:?--name needs a text}; shift ;;
	--ship-visual) visuals+=("${2:?--ship-visual needs \"SHIP RADIUS [PACK:SHEET]\"}"); shift ;;
	--open) open=1 ;;
	--offer-feature-packs) offer_feature_packs=1 ;;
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
case $name in *[\;\[\]\\]* | '') die "--name: not empty, and no ; [ ] or \\" ;; esac
ships=" Warbird Javelin Spider Leviathan Terrier Weasel Lancaster Shark "
for v in "${visuals[@]+"${visuals[@]}"}"; do
	read -r v_ship v_radius v_sheet v_extra <<<"$v"
	case $ships in *" $v_ship "*) ;; *) die "--ship-visual: no ship ${v_ship:-given} (one of$ships)" ;; esac
	case $v_radius in '' | *[!0-9]*) die "--ship-visual: radius 1 to 1024, not ${v_radius:-nothing}" ;; esac
	[ "$v_radius" -ge 1 ] && [ "$v_radius" -le 1024 ] || die "--ship-visual: radius 1 to 1024, not $v_radius"
	case $v_sheet in '' | [a-z0-9]*:[0-9]*) ;; *) die "--ship-visual: sheet as <pack id>:<sheet id>, not $v_sheet" ;; esac
	[ -z "$v_extra" ] || die "--ship-visual: SHIP RADIUS [PACK:SHEET], not $v"
done
command -v "$server" >/dev/null 2>&1 || [ -x "$server" ] || die "no oss-server at $server (use --server)"
[ -e "$zone/conf/global.conf" ] && die "$zone already holds a zone; move it aside to make a new one"

offered=
held=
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
		if [ "$offer_feature_packs" = 0 ]; then
			case $FEATURE_PACKS in *" $id "*)
				held="${held:+$held, }$id $ver"
				continue
				;;
			esac
		fi
		# The zone reads <pack id>-<version>.zip from its Directory.
		cp "$zip" "$zone/packs/$id-$ver.zip"
		offered="${offered:+$offered, }$id $ver"
	done
	[ -n "$offered$held" ] || die "no .zip in $packs"
	[ -z "$held" ] || echo "prepare-zone: not offered zone-wide (a feature ships it): $held"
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
	grep -qxF "$key = $value" "$conf" || die "could not set $section:$key in $conf"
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
# webstatus: arenas, players and public chat for the browser page, read-only,
# on loopback; Caddy serves it at /play/api/ (see docs/webstatus.md)
set_key "$conf" WebStatus Listen 127.0.0.1:5480
set_key "$conf" WebStatus ChatBridge 1
# owner settings, scripts and timers on, to try them (see docs/arenaown.md and
# docs/test-zone.md); a real zone chooses its own
set_key "$conf" Arenas OwnerWrites "settings, scripts, timers"
set_key "$conf" Arenas OwnerScripts on
set_key "$conf" Arenas OwnerSettings "all, Ship1:InitialSpeed int 0 5000, Flag:FlagDropOnDeath bool, Soccer:Mode choice 0|1|2|3"
modules=$zone/conf/modules.conf
[ -f "$modules" ] || die "oss-server --init-zone wrote no $modules"
grep -qx 'webstatus' "$modules" || printf '\n;; prepare-zone.sh: the browser page reads this at /play/api/\nwebstatus\n' >>"$modules"
# arenaown: loaded where the bundled zone has it commented out, else added
if ! grep -qx 'arenaown' "$modules"; then
	if grep -qx '; arenaown' "$modules"; then
		sed 's/^; arenaown$/arenaown/' "$modules" >"$modules.tmp" && mv "$modules.tmp" "$modules"
	else
		printf '\n;; prepare-zone.sh: owner settings, scripts and timers need this\narenaown\n' >>"$modules"
	fi
fi

arena_conf="$zone/arenas/(default)/arena.conf"
for v in "${visuals[@]+"${visuals[@]}"}"; do
	read -r v_ship v_radius v_sheet <<<"$v"
	[ -f "$arena_conf" ] || die "oss-server --init-zone wrote no $arena_conf"
	set_key "$arena_conf" ShipVisual "${v_ship}Radius" "$v_radius"
	if [ -n "$v_sheet" ]; then
		set_key "$arena_conf" ShipVisual "${v_ship}Sheet" "$v_sheet"
		case ", $offered," in
		*", ${v_sheet%%:*} "*) ;;
		*) echo "prepare-zone: warning: ${v_sheet%%:*} is not offered (--packs); $v_ship is drawn stock" >&2 ;;
		esac
	fi
	# The ship's own Radius too, so classic clients and the player's own
	# settings agree with everyone else (the settings packet holds 0-255).
	[ "$v_radius" -gt 255 ] || set_key "$arena_conf" "$v_ship" Radius "$v_radius"
	echo "prepare-zone: $v_ship has radius $v_radius${v_sheet:+ and sheet $v_sheet}"
done

[ "$open" = 0 ] || bash "$(dirname "$0")/open-zone.sh" "$zone"

echo "prepare-zone: wrote $zone (game port $port, ping $((port + 1)))"
[ -z "$offered" ] || echo "prepare-zone: offers $offered"
