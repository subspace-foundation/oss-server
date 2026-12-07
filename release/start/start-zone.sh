#!/bin/sh
# Starts the zone in this folder. Close this window, or press Ctrl+C, to stop it.
cd "$(dirname "$0")" || exit 1
exec ./oss-server --zone "$(pwd)/zone"
