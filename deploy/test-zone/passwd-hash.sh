#!/usr/bin/env bash
# passwd-hash.sh - the conf/passwd.conf line that gives a name its password,
# as ?passwd would write it (ASSS's hash, see crates/oss-server's auth_file).
#
#   deploy/test-zone/passwd-hash.sh <name>      the password is read from stdin
#
# It asks for the password without echoing it when run in a terminal, and
# prints one line to append to the zone's conf/passwd.conf, e.g.
#   users:Sysop = 0123456789abcdef0123456789abcdef
# Use it to give a staff name a password before opening a zone
# (open-zone.sh), since on an open zone a staff name can't register itself.
# Restart the zone afterwards, or let it pick the change up.
set -euo pipefail

usage() { sed -n '2,/^set -euo/p' "$0" | sed -e '$d' -e 's/^# \{0,1\}//'; }
die() { printf 'passwd-hash: %s\n' "$*" >&2; exit 2; }

[ $# -eq 1 ] || { usage >&2; exit 2; }
case $1 in -h | --help) usage; exit 0 ;; esac
name=$1
case $name in
'' | ' '* | *' ') die "a name with no spaces at either end, not '$name'" ;;
*:* | *=* | *\\*) die "a name with no : = or \\ in it" ;;
esac
if [ -t 0 ]; then
	printf 'password for %s: ' "$name" >&2
	stty -echo; trap 'stty echo' EXIT
	IFS= read -r password; stty echo; trap - EXIT; echo >&2
else
	IFS= read -r password || true
fi
[ -n "$password" ] || die "an empty password protects nothing"
NAME=$name PASSWORD=$password python3 -I -c '
import hashlib, os
name, pw = os.environ["NAME"], os.environ["PASSWORD"]
buf = bytearray(56)
# ASCII-only lowercasing, as hash_password in the server (to_ascii_lowercase)
n = bytes(b + 32 if 65 <= b <= 90 else b for b in name.encode("latin-1"))[:23]
p = pw.encode("latin-1")[:31]
buf[:len(n)] = n
buf[24:24 + len(p)] = p
print("users:%s = %s" % (name, hashlib.md5(bytes(buf)).hexdigest()))
'
