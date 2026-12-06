#!/usr/bin/env bash
# open-zone.sh - open a zone to everyone: any new name logs in, and the
# password it first uses becomes that name's password. Listed names (staff,
# anyone who set ?passwd) keep their own. The zone's data is not touched.
#
#   deploy/test-zone/open-zone.sh [--check] <zone-dir>
#
#   --check   change nothing; say whether the zone is open, and exit 0 if it
#             is, 1 if it is not (and 2 if it cannot be opened as it stands)
#
# In <zone-dir>/conf/passwd.conf it removes the zone password (ZonePassword,
# however written, with the comment the server writes above it) and sets
# [General] RegisterUnknown = yes (see that file's comments). Restart the zone
# afterwards. Running it on a zone that is already open changes nothing.
#
# It refuses, changing nothing, a zone with AllowUnknown = no (only listed
# names may enter; opening it is a different decision) and a zone with a
# staff.conf name that has no [Users] entry: an open zone never registers a
# staff name (the server refuses it, so nobody else can take it), which
# would leave that staff member unable to log in. Give each one a password
# first: append the line deploy/test-zone/passwd-hash.sh <name> prints to
# passwd.conf, or have an authenticated sysop run ?set_local_password on
# them while they are logged in. Or take the name out of staff.conf.
# (It reads staff.conf itself, not its #include files; the server checks
# those too.)
set -euo pipefail

usage() { sed -n '2,/^set -euo/p' "$0" | sed -e '$d' -e 's/^# \{0,1\}//'; }
die() { printf 'open-zone: %s\n' "$*" >&2; exit 2; }

check=0
zone=
while [ $# -gt 0 ]; do
	case $1 in
	--check) check=1 ;;
	-h | --help) usage; exit 0 ;;
	-*) die "unknown option $1 (see --help)" ;;
	*) [ -z "$zone" ] || die "one zone directory only"; zone=$1 ;;
	esac
	shift
done
[ -n "$zone" ] || die "which zone directory? (see --help)"
passwd=$zone/conf/passwd.conf
staff=$zone/conf/staff.conf
[ -f "$passwd" ] || die "no $passwd"

# entries <file> <section>: the lowercased keys of <section>, whether written
# under [section] or as "section:key = ..." (how the server appends a
# setting); one per line. Comments start with ; or #.
entries() {
	awk -v want="$2" '
		{ sub(/\r$/, "") }
		/^[ \t]*[;#]/ || !/=/ { if ($0 ~ /^\[/) { s = $0; gsub(/^\[[ \t]*|[ \t]*\].*$/, "", s); sec = tolower(s) } ; next }
		{
			k = $0; sub(/[ \t]*=.*$/, "", k); sub(/^[ \t]+/, "", k); k = tolower(k)
			if (want == "*") {
				n = index(k, ":"); s2 = n ? substr(k, 1, n - 1) : sec
				if (s2 == "grouppasswords") next
				if (n) k = substr(k, n + 1); print k; next
			}
			if (index(k, want ":") == 1) { print substr(k, length(want) + 2); next }
			if (sec == want && index(k, ":") == 0) print k
		}' "$1"
}

# value <section> <key>: the last value passwd.conf gives it ("" if none)
value() {
	awk -v section="$1" -v key="$2" '
		{ sub(/\r$/, "") }
		/^\[/ { s = $0; gsub(/^\[[ \t]*|[ \t]*\].*$/, "", s); sec = tolower(s); next }
		/^[ \t]*[;#]/ || !/=/ { next }
		{
			k = $0; sub(/[ \t]*=.*$/, "", k); sub(/^[ \t]+/, "", k); k = tolower(k)
			v = $0; sub(/^[^=]*=[ \t]*/, "", v); sub(/[ \t]+$/, "", v)
			if (k == section ":" key || (sec == section && k == key)) found = v
		}
		END { print found }' "$passwd"
}

truthy() { case $(printf '%s' "$1" | tr '[:upper:]' '[:lower:]') in y* | 1 | on | true) return 0 ;; *) return 1 ;; esac; }

allow=$(value general allowunknown)
if [ -n "$allow" ] && ! truthy "$allow"; then
	die "$passwd has AllowUnknown = $allow: only listed names may enter this zone, so it is not opened"
fi
is_open() { truthy "$(value general registerunknown)" && [ -z "$(value general zonepassword)" ]; }

if [ "$check" = 1 ]; then
	if is_open; then echo "open-zone: $zone is open"; exit 0; fi
	echo "open-zone: $zone is not open"; exit 1
fi

if [ -f "$staff" ]; then
	missing=$(comm -23 <(entries "$staff" '*' | sort -u) <(entries "$passwd" users | sort -u))
	[ -z "$missing" ] || die "staff.conf names with no [Users] entry in passwd.conf, which anyone could register once the zone is open: $(tr '\n' ' ' <<<"$missing")(an open zone never registers a staff name, so each needs a password first: append the line deploy/test-zone/passwd-hash.sh <name> prints to passwd.conf, or have an authenticated sysop run ?set_local_password on them; or take the name out of staff.conf)"
fi

if is_open; then
	echo "open-zone: $zone is already open"
	exit 0
fi

tmp=$(mktemp "$passwd.XXXXXX")
trap 'rm -f "$tmp"' EXIT
# Drops every ZonePassword (in [General] or as General:ZonePassword, with the
# "; zone password: ..." comment the server writes above it) and sets
# RegisterUnknown in [General], adding the section if there is none.
awk '
	function key(line,   k) { k = line; sub(/[ \t]*=.*$/, "", k); sub(/^[ \t]+/, "", k); return tolower(k) }
	function flush() { if (sec == "general" && !done) { print "RegisterUnknown = yes"; done = 1 } }
	{ sub(/\r$/, "") }
	/^\[/ {
		if (held != "") { print held; held = "" }
		flush()
		s = $0; gsub(/^\[[ \t]*|[ \t]*\].*$/, "", s); sec = tolower(s); print; next
	}
	/^; zone password: / { if (held != "") print held; held = $0; next }
	/^[ \t]*[;#]/ || !/=/ { if (held != "") { print held; held = "" } ; print; next }
	{
		k = key($0)
		if (k == "general:zonepassword" || (sec == "general" && k == "zonepassword")) { held = ""; next }
		if (held != "") { print held; held = "" }
		if (k == "general:registerunknown" || (sec == "general" && k == "registerunknown")) {
			if (!done) { print (index(k, ":") ? "General:" : "") "RegisterUnknown = yes"; done = 1 }
			next
		}
		print
	}
	END {
		if (held != "") print held
		flush()
		if (!done) { print ""; print "[General]"; print "RegisterUnknown = yes" }
	}' "$passwd" >"$tmp"
chmod --reference="$passwd" "$tmp" 2>/dev/null || chmod "$(stat -f %Lp "$passwd")" "$tmp"
chown --reference="$passwd" "$tmp" 2>/dev/null || true
mv "$tmp" "$passwd"
trap - EXIT
is_open || die "could not open $zone (check $passwd)"
echo "open-zone: $zone is open: a new name logs in with any password and keeps it; $(entries "$passwd" users | sort -u | grep -c . || true) listed name(s) keep their own. Restart the zone."
