#!/usr/bin/env bash
# Tests ci-changes.sh --classify: which changes count as documentation only.
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/ci-changes.sh"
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

# End to end, in a throwaway repository: a file the build reads, moved into
# docs/, is not a docs-only change (git diff must list the old path too).
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
(
  cd "$tmp"
  g() { git -c user.name=ci -c user.email=ci@invalid -c init.defaultBranch=main "$@"; }
  g init -q .
  mkdir -p crates/a docs
  printf 'a crate readme the build includes\n%.0s' 1 2 3 4 5 6 7 8 > crates/a/README.md
  g add . && g commit -qm base
  g mv crates/a/README.md docs/a.md
  g commit -qm move
  out="$(EVENT=merge_group MG_BASE="$(g rev-parse HEAD~1)" bash "$script" | tail -n 1)"
  if [ "$out" != "code=true" ]; then
    echo "FAIL: crates/a/README.md moved to docs/a.md gave $out, want code=true"
    exit 1
  fi
) || fail=1

if [ "$fail" -ne 0 ]; then exit 1; fi
echo "ci-changes.sh: all cases pass"
