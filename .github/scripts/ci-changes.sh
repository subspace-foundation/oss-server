#!/usr/bin/env bash
# Decides whether a CI run needs the Rust build and test steps.
#
# Prints `code=true` or `code=false` (to $GITHUB_OUTPUT when it is set, and to
# stdout). `code=false` means every file the change touches is documentation,
# so the Rust steps are skipped and the required checks report success without
# them. Anything else, and anything this script cannot work out, is
# `code=true`: a wrong "true" costs a full run, a wrong "false" lets a change
# through untested.
#
# What the change is, by event:
#   push to t/**      the whole branch: its merge base with main to HEAD. Not
#                     only the last push, or a docs commit on top of a failing
#                     code commit would turn the branch green.
#   push to main      the pushed range, `before`..HEAD.
#   merge_group       the group against its base, merge_group.base_sha..HEAD.
#   anything else     (workflow_dispatch) a full run.
#
# Documentation is: anything under docs/, the LICENSE file, and Markdown files
# outside crates/, examples/, zone/, deploy/, release/ and tools/. Those are
# never documentation here, Markdown included: the Rust tests read examples/
# and zone/, and the test job runs the deploy/ and release/ kits' own tests.
#
# Inputs, from the environment: EVENT (github.event_name), REF (github.ref),
# BEFORE (github.event.before), MG_BASE (github.event.merge_group.base_sha).
# The checkout needs history (fetch-depth: 0; blobless is enough).
#
# `ci-changes.sh --classify` reads file names on stdin and prints only true or
# false; .github/scripts/ci-changes-test.sh tests it that way.
set -euo pipefail

# true when the file needs the Rust steps.
is_code() {
  case "$1" in
    crates/* | examples/* | zone/* | deploy/* | release/* | tools/*) return 0 ;;
    docs/* | LICENSE | *.md) return 1 ;;
    *) return 0 ;;
  esac
}

# Reads file names on stdin; prints true unless there is at least one and all
# of them are documentation.
classify() {
  local f any=false
  while IFS= read -r f; do
    [ -n "$f" ] || continue
    any=true
    if is_code "$f"; then
      echo true
      return
    fi
  done
  if [ "$any" = true ]; then echo false; else echo true; fi
}

if [ "${1:-}" = "--classify" ]; then
  classify
  exit 0
fi

emit() {
  echo "code=$1"
  if [ -n "${GITHUB_OUTPUT:-}" ]; then echo "code=$1" >> "$GITHUB_OUTPUT"; fi
  if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    if [ "$1" = true ]; then
      echo "Rust build and test steps run: $2" >> "$GITHUB_STEP_SUMMARY"
    else
      echo "Rust build and test steps skipped: $2" >> "$GITHUB_STEP_SUMMARY"
    fi
  fi
  exit 0
}

zero=0000000000000000000000000000000000000000
base=""
case "${EVENT:-}" in
  push)
    if [ "${REF:-}" = refs/heads/main ]; then
      [ -n "${BEFORE:-}" ] && [ "${BEFORE}" != "$zero" ] && base="$BEFORE"
    else
      git fetch -q --filter=blob:none origin +refs/heads/main:refs/remotes/origin/main || emit true "could not fetch main"
      base="$(git merge-base origin/main HEAD)" || emit true "no merge base with main"
    fi
    ;;
  merge_group)
    base="${MG_BASE:-}"
    ;;
esac
[ -n "$base" ] || emit true "event ${EVENT:-unknown} always runs everything"
git cat-file -e "${base}^{commit}" 2>/dev/null || emit true "base ${base} is not in the checkout"

# --no-renames: a moved file is listed under its old path too, so moving a
# file the build reads into docs/ is not mistaken for a docs-only change.
files="$(git diff --no-renames --name-only "$base" HEAD)" || emit true "git diff failed"
echo "Changed since ${base}:"
printf '%s\n' "$files" | sed 's/^/  /'
if [ "$(printf '%s\n' "$files" | classify)" = false ]; then
  emit false "only documentation changed since ${base}"
else
  emit true "code changed since ${base}"
fi
