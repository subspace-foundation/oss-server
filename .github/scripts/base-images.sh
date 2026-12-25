#!/usr/bin/env bash
# Pulls the Packaging workflow's pinned base images, and says which copy of
# each it pulled (oss-server#610).
#
#   base-images.sh OUTPUT=VARIABLE ...
#   base-images.sh --pull REFERENCE ...
#
# Each VARIABLE names an environment variable holding one image, pinned by
# digest: `<registry>/<path>/<name>:<tag>@sha256:<digest>`, a Docker
# library image (rust, debian). For each, the script pulls a copy with that
# exact digest and writes `OUTPUT=<the reference it pulled>` to
# $GITHUB_OUTPUT, for `docker build` to use as its base. Every copy it
# accepts has the pinned digest, which `docker pull` checks, so the image is
# the same whichever copy is used.
#
# Why. The images used to be pulled anonymously from public.ecr.aws on
# every run. Amazon ECR Public limits how much data an anonymous client may
# pull, counted by its address, and GitHub's hosted runners share their
# addresses with everyone else's jobs. A runner whose address has used up
# its allowance is refused with "Data limit exceeded", which no retry within
# a job can outlast. Docker Hub refuses GitHub's runners at times too
# (oss-server#358), for the same kind of reason.
#
# So the images are kept in this repository owner's own container registry,
# ghcr.io/<owner>/ci-mirror/<name>, and pulled from there with the job's own
# GITHUB_TOKEN; no other secret is needed. The first run that misses one
# copies it there from the first upstream that has the pinned digest
# (public.ecr.aws, then Google's Docker Hub mirror, then Docker Hub), with
# skopeo, which keeps the manifest byte for byte, so the copy's digest is
# the pinned one. A run that can't log in or write there (a pull request
# from a fork has a read-only token) pulls straight from the upstreams in
# the same order, retrying a busy registry.
#
# `--pull` pulls exactly the references given (the first form's outputs, in
# a job that only needs to read them), retrying a busy registry, and logs in
# to ghcr.io first only if one of them is there.
#
# Either way it logs out of ghcr.io before it ends, so no step after it
# finds the token's login in docker's config. .github/scripts/
# base-images-test.sh runs every path against stand-in docker and skopeo.
#
# Environment: GITHUB_OUTPUT, GITHUB_REPOSITORY_OWNER, GITHUB_ACTOR and
# GITHUB_TOKEN (the last two may be empty, for no mirror). skopeo is the
# one on GitHub's Ubuntu runner image.

set -uo pipefail

retryable='toomanyrequests|too many requests|\b(429|5[0-9]{2})\b|bad gateway|service unavailable|gateway time-?out|internal server error|i/o timeout|connection reset|TLS handshake timeout|unexpected EOF|context deadline exceeded|Client\.Timeout exceeded'

mirror_root="ghcr.io/${GITHUB_REPOSITORY_OWNER,,}/ci-mirror"

# skopeo's own login, kept apart from docker's (which may use a helper).
auth_dir="$(mktemp -d)"
# A path skopeo creates: an empty file is not a valid auth file to it.
auth="$auth_dir/auth.json"

# Logged in to ghcr.io: the mirror can be read, and written if the token may.
mirror=0
# shellcheck disable=SC2329 # run by the EXIT trap
finish() {
  rm -rf "$auth_dir"
  if [ "$mirror" = 1 ]; then
    docker logout ghcr.io >/dev/null 2>&1 || echo "::warning::docker logout ghcr.io failed"
  fi
}
trap finish EXIT

log_in() {
  if [ -n "${GITHUB_TOKEN:-}" ] && [ -n "${GITHUB_ACTOR:-}" ]; then
    if printf '%s' "$GITHUB_TOKEN" | docker login ghcr.io -u "$GITHUB_ACTOR" --password-stdin >/dev/null 2>&1; then
      mirror=1
    else
      echo "::warning::could not log in to ghcr.io"
    fi
  fi
}

# pull REF: one `docker pull`, quiet; its output on failure goes to stdout.
pull_once() {
  local out
  if out="$(docker pull --quiet "$1" 2>&1)"; then
    return 0
  fi
  echo "$out"
  return 1
}

# pull_retrying REF: up to five tries, 10, 20, 40 and 80 s apart, while the
# registry only says it is busy. Anything else, such as a refused data
# allowance or a digest the registry doesn't have, ends the tries at once.
pull_retrying() {
  local ref="$1" try out wait=10
  for try in 1 2 3 4 5; do
    if out="$(pull_once "$ref")"; then
      return 0
    fi
    echo "$out"
    if ! grep -Eiq "$retryable" <<<"$out"; then
      return 1
    fi
    if [ "$try" = 5 ]; then
      echo "::warning::$ref still failed after $try tries"
      return 1
    fi
    echo "::warning::the registry refused $ref (try $try of 5); trying again in ${wait}s"
    sleep "$wait"
    wait=$((wait * 2))
  done
}

if [ "${1:-}" = --pull ]; then
  shift
  for ref in "$@"; do
    if [[ "$ref" == ghcr.io/* ]]; then
      log_in
      break
    fi
  done
  for ref in "$@"; do
    if ! [[ "$ref" =~ @sha256:[0-9a-f]{64}$ ]]; then
      echo "::error::'$ref' is not pinned by digest"
      exit 1
    fi
    pull_retrying "$ref" || { echo "::error::could not pull $ref"; exit 1; }
    echo "pulled $ref"
  done
  exit 0
fi

log_in
[ "$mirror" = 1 ] || echo "::warning::not logged in to ghcr.io; pulling the base images from their upstreams"

status=0
for pair in "$@"; do
  output="${pair%%=*}"
  variable="${pair#*=}"
  pinned="${!variable:-}"
  if ! [[ "$pinned" =~ ^([^@]+)/([a-z0-9._-]+):([A-Za-z0-9._-]+)@(sha256:[0-9a-f]{64})$ ]]; then
    echo "::error::$variable must be <registry>/<path>/<name>:<tag>@sha256:<digest>, got '$pinned'"
    status=1
    continue
  fi
  path="${BASH_REMATCH[1]}/${BASH_REMATCH[2]}"
  name="${BASH_REMATCH[2]}"
  tag="${BASH_REMATCH[3]}"
  digest="${BASH_REMATCH[4]}"
  upstreams=("$path" "mirror.gcr.io/library/$name" "docker.io/library/$name")
  kept="$mirror_root/$name"

  used=""
  if [ "$mirror" = 1 ]; then
    if pull_once "$kept@$digest" >/dev/null; then
      used="$kept@$digest"
    elif ! command -v skopeo >/dev/null 2>&1; then
      echo "::warning::skopeo is not installed, so $name@$digest can't be kept in $kept; pulling it from its upstreams"
    elif ! printf '%s' "$GITHUB_TOKEN" | skopeo login --authfile "$auth" -u "$GITHUB_ACTOR" --password-stdin ghcr.io; then
      echo "::warning::skopeo could not log in to ghcr.io (above), so $name@$digest can't be kept in $kept; pulling it from its upstreams"
    else
      for from in "${upstreams[@]}"; do
        echo "copying $from@$digest to $kept:$tag"
        if skopeo copy --all --preserve-digests --retry-times 3 \
             --dest-authfile "$auth" \
             "docker://$from@$digest" "docker://$kept:$tag"; then
          if pull_retrying "$kept@$digest"; then
            used="$kept@$digest"
          fi
          break
        fi
      done
      [ -n "$used" ] || echo "::warning::could not keep $name@$digest in $kept; pulling it from its upstreams"
    fi
  fi

  if [ -z "$used" ]; then
    for from in "${upstreams[@]}"; do
      if pull_retrying "$from@$digest"; then
        used="$from@$digest"
        break
      fi
    done
  fi

  if [ -z "$used" ]; then
    echo "::error::no registry gave $name@$digest"
    status=1
    continue
  fi
  echo "pulled $used"
  echo "$output=$used" >> "$GITHUB_OUTPUT"
done
exit "$status"
