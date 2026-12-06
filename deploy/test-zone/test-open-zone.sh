#!/usr/bin/env bash
# test-open-zone.sh - tests for open-zone.sh, on throwaway zone folders.
#
#   bash deploy/test-zone/test-open-zone.sh
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
open=$here/open-zone.sh
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
fails=0 n=0
ok() { n=$((n + 1)); printf 'ok   %s\n' "$1"; }
bad() { n=$((n + 1)); fails=$((fails + 1)); printf 'FAIL %s\n' "$1"; [ -z "${2:-}" ] || printf '%s\n' "$2" | sed 's/^/     /'; }
check() { if eval "$2"; then ok "$1"; else bad "$1" "$(cat "$T/out" 2>/dev/null)"; fi; }

# zone <name> <passwd.conf text> [staff.conf text]: a zone folder with those files
zone() {
	mkdir -p "$T/$1/conf"
	printf '%b' "$2" >"$T/$1/conf/passwd.conf"
	[ $# -lt 3 ] || printf '%b' "$3" >"$T/$1/conf/staff.conf"
	echo "$T/$1"
}
run() { bash "$open" "$@" >"$T/out" 2>&1; }

# The live shape: the shipped [General]/[Users], then the zone password the server appended.
Z=$(zone gen '[General]\nAllowUnknown = yes\n\n[Users]\nboss = 0123456789abcdef0123456789abcdef\n; zone password: any name may log in with this\nGeneral:ZonePassword = abcdefghijkmnpqr\n\n' '[(global)]\nboss = sysop\n')
cp "$Z/conf/staff.conf" "$T/staff-before"
run --check "$Z"; [ $? = 1 ] && ok "--check exits 1 when closed" || bad "--check exits 1 when closed"
run "$Z"; check "opens a zone with a generated zone password" '[ $? = 0 ] && grep -q "is open" "$T/out"'
check "the zone password and its comment are gone" '! grep -qi "zonepassword\|zone password:" "$Z/conf/passwd.conf"'
check "RegisterUnknown = yes is in [General]" 'awk "/^\\[General\\]/{g=1;next} /^\\[/{g=0} g && /^RegisterUnknown = yes\$/{f=1} END{exit !f}" "$Z/conf/passwd.conf"'
check "listed names keep their passwords" 'grep -qx "boss = 0123456789abcdef0123456789abcdef" "$Z/conf/passwd.conf"'
check "staff.conf is untouched" 'cmp -s "$Z/conf/staff.conf" "$T/staff-before"'
run --check "$Z"; [ $? = 0 ] && ok "--check exits 0 when open" || bad "--check exits 0 when open" "$(cat "$T/out")"
cp "$Z/conf/passwd.conf" "$T/opened"
run "$Z"; check "a second run changes nothing" '[ $? = 0 ] && grep -q "already open" "$T/out" && cmp -s "$Z/conf/passwd.conf" "$T/opened"'

Z=$(zone section '[General]\nAllowUnknown = yes\nZonePassword = hunter2\nRegisterUnknown = no\n[Users]\n')
run "$Z"; check "a hand-written ZonePassword in [General] goes, RegisterUnknown = no becomes yes" \
	'[ $? = 0 ] && ! grep -qi "zonepassword" "$Z/conf/passwd.conf" && grep -qx "RegisterUnknown = yes" "$Z/conf/passwd.conf" && [ "$(grep -ci registerunknown "$Z/conf/passwd.conf")" = 1 ]'

Z=$(zone nogeneral '[Users]\n')
run "$Z"; check "adds [General] when there is none" '[ $? = 0 ] && grep -qx "\\[General\\]" "$Z/conf/passwd.conf" && grep -qx "RegisterUnknown = yes" "$Z/conf/passwd.conf"'

Z=$(zone appended '[General]\nAllowUnknown = yes\n[Users]\nGeneral:RegisterUnknown = no\n')
run "$Z"; check "an appended General:RegisterUnknown = no is turned on, not left to win" \
	'[ $? = 0 ] && [ "$(grep -ci registerunknown "$Z/conf/passwd.conf")" = 1 ] && bash "$open" --check "$Z" >/dev/null'

Z=$(zone closed '[General]\nAllowUnknown = no\n[Users]\n')
cp "$Z/conf/passwd.conf" "$T/before"
run "$Z"; check "refuses AllowUnknown = no, changing nothing" '[ $? = 2 ] && grep -q "AllowUnknown = no" "$T/out" && cmp -s "$Z/conf/passwd.conf" "$T/before"'

Z=$(zone squat '[General]\nAllowUnknown = yes\nZonePassword = x\n[Users]\nboss = 0123456789abcdef0123456789abcdef\n' '[(global)]\nboss = sysop\n[somearena]\nHelper = mod\n(global):Late = smod\n[GroupPasswords]\nsmod = grouppw\n')
cp "$Z/conf/passwd.conf" "$T/before"
run "$Z"; check "refuses staff names with no [Users] entry, naming them, changing nothing" \
	'[ $? = 2 ] && grep -q "helper" "$T/out" && grep -q "late" "$T/out" && ! grep -q "boss" "$T/out" && ! grep -q "smod " "$T/out" && grep -q "passwd-hash.sh" "$T/out" && cmp -s "$Z/conf/passwd.conf" "$T/before"'
printf 'Users:Helper = any\nusers:late = 0123456789abcdef0123456789abcdef\n' >>"$Z/conf/passwd.conf"
run "$Z"; check "staff listed in either form of [Users] are enough" '[ $? = 0 ]'

run; check "no zone folder is an error" '[ $? = 2 ]'
check "passwd-hash.sh prints the line ?passwd would (a hash the server accepted in a play test)" \
	'[ "$(echo sysop-local-pw | bash "$here/passwd-hash.sh" Sysop)" = "users:Sysop = b27bd307ab49b3365f95b529241101f0" ]'
check "passwd-hash.sh lowercases ASCII only, as the server does (É stays É)" \
	'[ "$(echo pw | bash "$here/passwd-hash.sh" "Ébc")" = "users:Ébc = $(python3 -I -c "import hashlib; b = bytearray(56); n = \"Ébc\".encode(\"latin-1\"); b[:len(n)] = n; b[24:26] = b\"pw\"; print(hashlib.md5(bytes(b)).hexdigest())")" ]'
check "passwd-hash.sh refuses a trailing space and an empty password" \
	'! echo pw | bash "$here/passwd-hash.sh" "Sysop " 2>/dev/null && ! echo | bash "$here/passwd-hash.sh" Sysop 2>/dev/null'
run "$T/nothing"; check "a folder with no passwd.conf is an error" '[ $? = 2 ]'

printf '%d tests, %d failed\n' "$n" "$fails"
[ "$fails" = 0 ]
