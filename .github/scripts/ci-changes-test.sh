#!/usr/bin/env bash
# Tests ci-changes.sh --classify: which changes count as documentation only.
set -euo pipefail

script="$(dirname "$0")/ci-changes.sh"
fail=0

check() {
  local want="$1" got
  shift
  got="$(printf '%s\n' "$@" | bash "$script" --classify)"
  if [ "$got" != "$want" ]; then
    echo "FAIL: [$*] gave $got, want $want"
    fail=1
  fi
}

# Documentation only: the Rust steps can be skipped.
check false README.md
check false docs/architecture.md docs/adr/0002-arena-ownership.md
check false LICENSE CONTRIBUTING.md SECURITY.md

# Anything else needs them.
check true crates/oss-server/src/main.rs
check true README.md Cargo.lock
check true docs/architecture.md oss-core.rev
check true .github/workflows/ci.yml
check true Dockerfile
check true install.sh
# Markdown the Rust tests or the test job read.
check true examples/lua/ctf/README.md
check true zone/README.md
check true deploy/test-zone/README.md
check true release/README.md
check true crates/oss-server/README.md
# Nothing at all: run everything.
check true ""

if [ "$fail" -ne 0 ]; then exit 1; fi
echo "ci-changes.sh: all cases pass"
