#!/usr/bin/env bash
# make-zone.sh - write the zone that ships inside the server download: the
# bundled zone, open to everyone, on port 5000, with packs ready to offer.
#
#   release/make-zone.sh --server PATH --client DIR <zone-dir>
#
#   --server PATH   the oss-server binary that writes the bundled zone
#   --client DIR    an oss-client checkout: the pack zips come from it
#   --list FILE     which packs, and which are offered (default:
#                   release/zone-packs.txt beside this script)
#
# Each pack goes into <zone-dir>/packs as <pack id>-<version>.zip, the name
# the zone reads. The offered ones are switched on; the spare ones are listed
# in conf/global.conf beside Optional, ready to switch on.
#
# What the person who downloads it gets, with nothing to edit:
#   * an open zone (deploy/test-zone/open-zone.sh): any new name logs in, and
#     the password it first uses becomes that name's own; no shared zone
#     password to find in a log
#   * the game port 5000 (UDP; 5001 answers pings), the port the guide names
#   * the offered packs switched on, with their server side where they have one
#     ([VoiceMenu] Packs for the Voice Menu)
#   * no webstatus: prepare-zone.sh turns it on for the test zone's browser
#     page, which a zone on someone's own computer does not have
#
# It refuses a <zone-dir> that already exists.
set -euo pipefail

usage() { sed -n '2,/^set -euo/p' "$0" | sed -e '$d' -e 's/^# \{0,1\}//'; }
die() { printf 'make-zone: %s\n' "$*" >&2; exit 1; }

here=$(cd "$(dirname "$0")" && pwd)
kit=$here/../deploy/test-zone
server=
client=
list=$here/zone-packs.txt
zone=
while [ $# -gt 0 ]; do
	case $1 in
	--server) server=${2:?--server needs a path}; shift ;;
	--client) client=${2:?--client needs a folder}; shift ;;
	--list) list=${2:?--list needs a file}; shift ;;
	-h | --help) usage; exit 0 ;;
	-*) die "unknown option $1 (see --help)" ;;
	*) [ -z "$zone" ] || die "one zone directory only"; zone=$1 ;;
	esac
	shift
done
[ -n "$zone" ] || die "which directory? (see --help)"
[ -n "$server" ] || die "--server is required"
[ -n "$client" ] || die "--client is required"
[ -d "$client" ] || die "--client: no folder $client"
[ -f "$list" ] || die "no pack list $list"
[ ! -e "$zone" ] || die "$zone already exists; make-zone writes a new zone only"
command -v unzip >/dev/null || die "needs unzip"

# Read the list, and check every pack it names before writing anything.
gather=$(mktemp -d)
trap 'rm -rf "$gather"' EXIT
offer=
while read -r path role rest; do
	case $path in '' | '#'*) continue ;; esac
	[ -z "$rest" ] || die "$list: one zip and one role per line, not: $path $role $rest"
	case $role in offer | spare) ;; *) die "$list: $path: role offer or spare, not ${role:-nothing}" ;; esac
	zip=$client/$path
	[ -f "$zip" ] || die "no $path in $client"
	manifest=$(unzip -p "$zip" manifest.toml 2>/dev/null) || die "$zip has no manifest.toml"
	id=$(printf '%s\n' "$manifest" | sed -n 's/^pack_id = "\([a-z0-9.-]*\)"$/\1/p')
	ver=$(printf '%s\n' "$manifest" | sed -n 's/^version = "\([0-9]*\.[0-9]*\.[0-9]*\)"$/\1/p')
	[ -n "$id" ] && [ -n "$ver" ] || die "no pack_id or version in $zip's manifest.toml"
	[ ! -e "$gather/$id-$ver.zip" ] || die "$list names $id twice"
	cp "$zip" "$gather/$id-$ver.zip"
	[ "$role" = spare ] || offer="${offer:+$offer }$id"
done <"$list"
[ -n "$offer" ] || die "$list offers no pack"

# prepare-zone.sh offers every zip in the folder it is given, so hand it only
# the offered ones, then copy the rest in beside them. zone-packs.txt is a
# deliberate list, so --offer-feature-packs: offer the packs an official
# feature also ships (time-trial) as the list says, instead of leaving them
# out as a test zone does.
offered_dir=$gather/offered
mkdir -p "$offered_dir"
for id in $offer; do cp "$gather/$id"-*.zip "$offered_dir/"; done

bash "$kit/prepare-zone.sh" --server "$server" --packs "$offered_dir" --port 5000 \
	--offer-feature-packs \
	--name "My SubSpace zone" --open "$zone"

conf=$zone/conf/global.conf
modules=$zone/conf/modules.conf
spare=
for zip in "$gather"/*.zip; do
	base=$(basename "$zip" .zip)
	id=${base%-*}
	case " $offer " in *" $id "*) continue ;; esac
	cp "$zip" "$zone/packs/"
	spare="${spare:+$spare, }$id ${base##*-}"
done

# The test zone's browser page is not part of a zone on someone's computer:
# take webstatus back out (prepare-zone.sh added it at the end of each file).
awk '
	/^;; prepare-zone.sh: the browser page reads this/ { skip = 1; next }
	skip && /^webstatus$/ { skip = 0; next }
	{ skip = 0; print }' "$modules" >"$modules.tmp" && mv "$modules.tmp" "$modules"
awk '
	/^\[/ { s = $0; gsub(/^\[[ \t]*|[ \t]*\].*$/, "", s); in_ws = (tolower(s) == "webstatus") }
	in_ws && /^(Listen|ChatBridge) = / { print "; " $0; next }
	{ print }' "$conf" >"$conf.tmp" && mv "$conf.tmp" "$conf"
! grep -qx 'webstatus' "$modules" || die "could not take webstatus out of $modules"

# A pack with a server side needs that side told which packs it serves.
voice=
for id in $offer; do
	case $id in *voice-menu) voice="${voice:+$voice }$id" ;; esac
done
if [ -n "$voice" ]; then
	awk -v packs="$voice" '
		/^\[/ { s = $0; gsub(/^\[[ \t]*|[ \t]*\].*$/, "", s); in_vm = (tolower(s) == "voicemenu") }
		in_vm && !done && /^;?[ \t]*Packs[ \t]*=/ { print "Packs = " packs; done = 1; next }
		{ print }' "$conf" >"$conf.tmp" && mv "$conf.tmp" "$conf"
	grep -qx "Packs = $voice" "$conf" || die "could not set VoiceMenu:Packs in $conf"
fi

# Say which other packs are already in packs/, right where a zone owner
# switches one on.
if [ -n "$spare" ]; then
	awk -v spare="$spare" '
		/^\[/ { s = $0; gsub(/^\[[ \t]*|[ \t]*\].*$/, "", s); in_p = (tolower(s) == "packs") }
		{ print }
		in_p && !done && /^Optional = / {
			print ";; More packs are already in the packs folder. To offer one, add it"
			print ";; to Optional above, separated by a comma, and restart the zone:"
			print ";;   " spare
			done = 1
		}' "$conf" >"$conf.tmp" && mv "$conf.tmp" "$conf"
fi

bash "$kit/open-zone.sh" --check "$zone" >/dev/null || die "$zone is not open"
echo "make-zone: wrote $zone: open, port 5000, offering: $offer"
[ -z "$spare" ] || echo "make-zone: also in packs/, not offered: $spare"
