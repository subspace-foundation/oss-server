#!/usr/bin/env bash
# test-prepare-zone.sh - tests for prepare-zone.sh's pack offer, with a stand-in
# oss-server (its --init-zone writes a bare zone) and invented pack zips.
#
#   bash deploy/test-zone/test-prepare-zone.sh
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
prepare=$here/prepare-zone.sh
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
fails=0 n=0
ok() { n=$((n + 1)); printf 'ok   %s\n' "$1"; }
bad() { n=$((n + 1)); fails=$((fails + 1)); printf 'FAIL %s\n' "$1"; [ -z "${2:-}" ] || printf '%s\n' "$2" | sed 's/^/     /'; }
check() { if eval "$2"; then ok "$1"; else bad "$1" "$(cat "$T/out" 2>/dev/null)"; fi; }

# a stand-in oss-server: --init-zone <dir> writes the files prepare-zone.sh edits
cat >"$T/oss-server" <<'SH'
#!/usr/bin/env bash
[ "$1" = --init-zone ] || exit 2
mkdir -p "$2/conf"
printf '[Listen]\nPort = 5000\n\n[Packs]\n; Optional =\n' >"$2/conf/global.conf"
printf 'chat\nlua\n' >"$2/conf/modules.conf"
SH
chmod +x "$T/oss-server"
# one that writes the bundled zone's layout: [Arenas] and its keys commented
# out in global.conf, arenaown commented out in modules.conf
cat >"$T/oss-server-bundled" <<'SH'
#!/usr/bin/env bash
[ "$1" = --init-zone ] || exit 2
mkdir -p "$2/conf"
printf '[Listen]\nPort = 5000\n\n; [Arenas]\n;; Which kinds of write\n; OwnerWrites =\n; OwnerSettings =\n\n[Misc]\nGreet = 1\n' >"$2/conf/global.conf"
printf 'chat\n;; arenas players own\n; arenaown\n; assistant\nlua\n' >"$2/conf/modules.conf"
SH
chmod +x "$T/oss-server-bundled"

# pack <file> <pack_id> <version>: a zip holding just a manifest
pack() {
	python3 - "$T/packs/$1" "$2" "$3" <<'PY'
import sys, zipfile
path, pid, ver = sys.argv[1:4]
with zipfile.ZipFile(path, "w") as z:
    z.writestr("manifest.toml", f'pack_id = "{pid}"\nversion = "{ver}"\n')
PY
}
mkdir -p "$T/packs"
pack lighting.zip example.lighting 1.0.0
pack ctf-hud.zip foundation.ctf-hud 1.1.2
pack hold-base-hud.zip foundation.hold-base-hud 1.1.1
pack escort-hud.zip foundation.escort-hud 1.2.0
pack round-hud.zip foundation.round-hud 1.0.0
pack time-trial.zip foundation.time-trial 1.0.0
optional() { sed -n 's/^Optional = //p' "$1/conf/global.conf"; }
feature_packs="foundation.ctf-hud foundation.hold-base-hud foundation.escort-hud foundation.round-hud foundation.time-trial"

Z=$T/default
bash "$prepare" --server "$T/oss-server" --packs "$T/packs" "$Z" >"$T/out" 2>&1
check "the default run succeeds" '[ $? = 0 ]'
check "it offers the other packs zone-wide" '[ "$(optional "$Z")" = "example.lighting 1.0.0" ]'
for id in $feature_packs; do
	check "it doesn't offer $id zone-wide, nor serve it" '! optional "$Z" | grep -q "$id" && ! ls "$Z/packs" | grep -q "^$id-"'
done
arenas() { sed -n '/^\[Arenas\]/,/^\[/p' "$1/conf/global.conf"; }
check "it turns owner scripts on" 'arenas "$Z" | grep -qx "OwnerScripts = on"'
check "it takes owner settings, scripts and timers" 'arenas "$Z" | grep -qx "OwnerWrites = settings, scripts, timers"'
check "it opens every setting that isn't locked, typing a few" 'arenas "$Z" | grep -qx "OwnerSettings = all, Ship1:InitialSpeed int 0 5000, Flag:FlagDropOnDeath bool, Soccer:Mode choice 0|1|2|3"'
check "it loads arenaown once" '[ "$(grep -cx arenaown "$Z/conf/modules.conf")" = 1 ]'
check "it says which it left out, in one line" '[ "$(grep -c "^prepare-zone: not offered zone-wide (a feature ships it): " "$T/out")" = 1 ] && grep "not offered zone-wide" "$T/out" | grep -q "foundation.ctf-hud 1.1.2" && grep "not offered zone-wide" "$T/out" | grep -q "foundation.time-trial 1.0.0"'

Z=$T/offered
bash "$prepare" --server "$T/oss-server" --packs "$T/packs" --offer-feature-packs "$Z" >"$T/out" 2>&1
check "--offer-feature-packs succeeds" '[ $? = 0 ]'
for id in $feature_packs; do
	check "--offer-feature-packs offers $id zone-wide and serves it" 'optional "$Z" | grep -q "$id " && ls "$Z/packs" | grep -q "^$id-"'
done
check "--offer-feature-packs leaves nothing out" '! grep -q "not offered zone-wide" "$T/out" && optional "$Z" | grep -q "example.lighting 1.0.0"'

# a folder of feature packs only: no zone-wide list, and no error
mkdir -p "$T/only" && cp "$T/packs/ctf-hud.zip" "$T/only/"
Z=$T/only-zone
bash "$prepare" --server "$T/oss-server" --packs "$T/only" "$Z" >"$T/out" 2>&1
check "a folder of feature packs only makes a zone offering none" '[ $? = 0 ] && [ -z "$(optional "$Z")" ]'

# the bundled zone's layout: arenaown is loaded where it stands, one live
# [Arenas] section gets the three keys, and the commented lines stay
Z=$T/bundled
bash "$prepare" --server "$T/oss-server-bundled" "$Z" >"$T/out" 2>&1
check "the bundled zone's files make a zone" '[ $? = 0 ]'
check "arenaown is loaded in its own place" '[ "$(sed -n 1,5p "$Z/conf/modules.conf" | tr "\n" "|")" = "chat|;; arenas players own|arenaown|; assistant|lua|" ] && [ "$(grep -cx arenaown "$Z/conf/modules.conf")" = 1 ]'
check "it makes one live [Arenas] section, with the three keys" '[ "$(grep -cx "\[Arenas\]" "$Z/conf/global.conf")" = 1 ] && [ "$(arenas "$Z" | grep -c "^Owner")" = 3 ] && arenas "$Z" | grep -qx "OwnerScripts = on"'
check "it leaves the commented lines and other sections as they were" 'grep -qx "; \[Arenas\]" "$Z/conf/global.conf" && grep -qx "; OwnerWrites =" "$Z/conf/global.conf" && sed -n "/^\[Misc\]/,/^\[/p" "$Z/conf/global.conf" | grep -qx "Greet = 1"'

echo "$n cases, $fails failed"
[ "$fails" = 0 ]
