#!/usr/bin/env bash
# fetch-play.sh - put the browser client's page in <dir>: the play/ folder of
# subspace-browser-client's release, checked against its pinned SHA-256, with
# the test zone's config.json beside it.
#
#   deploy/test-zone/fetch-play.sh <dir>
#
# An existing <dir>/config.json is kept (it is the operator's); the template
# from deploy/test-zone/play/config.json is written only when there is none.
# Needs curl (or gh), tar and shasum or sha256sum.
set -euo pipefail

VERSION=0.1.0
SHA256=b237460d59ee49fc2b118c123027dda03b0b734429bb58737b1049a2febafb66
URL=https://github.com/subspace-foundation/subspace-browser-client/releases/download/v$VERSION/subspace-browser-client-$VERSION.tar.gz

die() { printf 'fetch-play: %s\n' "$*" >&2; exit 1; }
[ $# -eq 1 ] || die "usage: $0 <dir>"
dest=$1
here=$(cd "$(dirname "$0")" && pwd)

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
tarball=$tmp/client.tar.gz
curl -fsSL -o "$tarball" "$URL" || die "could not download $URL"
if command -v sha256sum >/dev/null; then
	got=$(sha256sum "$tarball" | cut -d' ' -f1)
else
	got=$(shasum -a 256 "$tarball" | cut -d' ' -f1)
fi
[ "$got" = "$SHA256" ] || die "SHA-256 mismatch: got $got, expected $SHA256"
mkdir -p "$tmp/x"
tar -xzf "$tarball" -C "$tmp/x"
play=$(find "$tmp/x" -maxdepth 2 -type d -name play | head -n 1)
[ -n "$play" ] && [ -f "$play/index.html" ] || die "no play/ folder in the release"

mkdir -p "$dest"
kept=
[ ! -f "$dest/config.json" ] || { cp "$dest/config.json" "$tmp/config.json"; kept=1; }
cp -R "$play/." "$dest/"
if [ -n "$kept" ]; then
	cp "$tmp/config.json" "$dest/config.json"
	echo "fetch-play: kept your $dest/config.json"
else
	cp "$here/play/config.json" "$dest/config.json"
	echo "fetch-play: wrote $dest/config.json from the template: set zone and gateway in it"
fi
echo "fetch-play: subspace-browser-client $VERSION in $dest"
