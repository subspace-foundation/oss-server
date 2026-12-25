#!/usr/bin/env bash
# Tests base-images.sh against stand-in `docker` and `skopeo` commands: which
# copy of an image it pulls, what it copies, and that it logs out of ghcr.io.
# No registry is reached.
set -uo pipefail

script="$(cd "$(dirname "$0")" && pwd)/base-images.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"

# STUB_OK lists what succeeds: a reference to pull, `login`, or
# `copy:<source>`. A pull from public.ecr.aws that isn't listed is refused
# for a data limit; anything else is unknown. A successful copy makes later
# pulls from ghcr.io succeed. Every call is logged to STUB_LOG.
cat > "$work/bin/docker" <<'EOF'
#!/usr/bin/env bash
case "$1" in
  login) cat >/dev/null; echo "login" >> "$STUB_LOG"
         grep -qw login <<<"$STUB_OK" && exit 0; echo "denied"; exit 1;;
  logout) echo "logout $2" >> "$STUB_LOG"; exit 0;;
  pull) ref="${*: -1}"; echo "pull $ref" >> "$STUB_LOG"
        grep -qF -- " $ref " <<<" $STUB_OK " && exit 0
        [[ "$ref" == ghcr.io/* && -f "$STUB_LOG.copied" ]] && exit 0
        if [[ "$ref" == public.ecr.aws/* ]]; then
          echo "Error response from daemon: error from registry: Data limit exceeded"
        else
          echo "manifest unknown"
        fi
        exit 1;;
esac
exit 1
EOF
cat > "$work/bin/skopeo" <<'EOF'
#!/usr/bin/env bash
case "$1" in
  login) cat >/dev/null; exit 0;;
  copy) src="${*: -2:1}"; src="${src#docker://}"; echo "copy $src" >> "$STUB_LOG"
        grep -qF -- " copy:$src " <<<" $STUB_OK " && { touch "$STUB_LOG.copied"; exit 0; }
        exit 1;;
esac
exit 1
EOF
chmod +x "$work/bin/docker" "$work/bin/skopeo"

D="sha256:$(printf 'a%.0s' $(seq 64))"
export RUST_IMAGE="public.ecr.aws/docker/library/rust:1.100.0-bookworm@$D"
export GITHUB_REPOSITORY_OWNER=Example-Org GITHUB_ACTOR=ci-bot
MIRROR="ghcr.io/example-org/ci-mirror/rust@$D"
export STUB_LOG="$work/log" GITHUB_OUTPUT="$work/out"
fail=0

# run OK TOKEN ARGS...: runs the script; sets rc, out (its outputs) and log.
run() {
  export STUB_OK="$1" GITHUB_TOKEN="$2"
  shift 2
  : > "$STUB_LOG"
  : > "$GITHUB_OUTPUT"
  rm -f "$STUB_LOG.copied"
  PATH="$work/bin:$PATH" bash "$script" "$@" >/dev/null 2>&1
  rc=$?
  out="$(cat "$GITHUB_OUTPUT")"
  log="$(cat "$STUB_LOG")"
}

expect() {
  local label="$1" want_rc="$2" want_out="$3" want_log="$4"
  if [ "$rc" != "$want_rc" ] || [ "$out" != "$want_out" ] || [ "$log" != "$want_log" ]; then
    printf 'FAIL: %s\n  rc %s, want %s\n  out [%s]\n  want [%s]\n  log [%s]\n  want [%s]\n' \
      "$label" "$rc" "$want_rc" "$out" "$want_out" "$log" "$want_log"
    fail=1
  fi
}

run "login $MIRROR" token rust=RUST_IMAGE
expect "the copy is there" 0 "rust=$MIRROR" "login
pull $MIRROR
logout ghcr.io"

run "login copy:mirror.gcr.io/library/rust@$D" token rust=RUST_IMAGE
expect "no copy; ECR refuses; copied from Google's mirror" 0 "rust=$MIRROR" "login
pull $MIRROR
copy public.ecr.aws/docker/library/rust@$D
copy mirror.gcr.io/library/rust@$D
pull $MIRROR
logout ghcr.io"

run "docker.io/library/rust@$D" "" rust=RUST_IMAGE
expect "no token: straight from the upstreams, past ECR's refusal" 0 "rust=docker.io/library/rust@$D" "pull public.ecr.aws/docker/library/rust@$D
pull mirror.gcr.io/library/rust@$D
pull docker.io/library/rust@$D"

run "mirror.gcr.io/library/rust@$D" token rust=RUST_IMAGE
expect "login refused: no logout, upstreams" 0 "rust=mirror.gcr.io/library/rust@$D" "login
pull public.ecr.aws/docker/library/rust@$D
pull mirror.gcr.io/library/rust@$D"

run "login" token rust=RUST_IMAGE
expect "nobody has it" 1 "" "login
pull $MIRROR
copy public.ecr.aws/docker/library/rust@$D
copy mirror.gcr.io/library/rust@$D
copy docker.io/library/rust@$D
pull public.ecr.aws/docker/library/rust@$D
pull mirror.gcr.io/library/rust@$D
pull docker.io/library/rust@$D
logout ghcr.io"

export RUST_IMAGE="rust:latest"
run "login" token rust=RUST_IMAGE
expect "not pinned by digest" 1 "" "login
logout ghcr.io"

run "login $MIRROR" token --pull "$MIRROR"
expect "--pull from ghcr.io logs in and out" 0 "" "login
pull $MIRROR
logout ghcr.io"

run "docker.io/library/rust@$D" token --pull "docker.io/library/rust@$D"
expect "--pull from an upstream doesn't log in" 0 "" "pull docker.io/library/rust@$D"

run "login" token --pull "ghcr.io/example-org/ci-mirror/rust:latest"
expect "--pull refuses a reference with no digest" 1 "" "login
logout ghcr.io"

[ "$fail" = 0 ] && echo "base-images.sh: all cases pass"
exit "$fail"
