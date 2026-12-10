#!/usr/bin/env bash
# One-time real-wire Noite -> Outer publish-gate fixture.
#
#   OUTER_NOITE_PUBLISH_GATE_IMAGE=<exact tag+digest> e2e/noite-publish-gate-fixture.sh up
#   e2e/noite-publish-gate-fixture.sh down <state-dir>
#
# `up` starts a disposable hosted Noite stack (unique compose project and
# ports, host networking), bootstraps a service grant, seeds and deploys
# e2e/noite-data-fixture (clean v1), then writes <state-dir>/fixture.env for
# crates/outer/tests/noite_publish_gate_contract.rs. The test binds the real
# Outer gate on the loopback gate port, then drives a clean v2 deploy (must
# activate) and a flagged v3 deploy (must be refused, v2 stays live).
#
# The seed deploy runs without the hook; the fixture then recreates the same
# Noite container/volumes with NOITE_PUBLISH_GATE_ON_ERROR=deny and the gate
# URL/secret. Nothing here touches prod.
set -euo pipefail

usage() { echo "usage: $0 up|down [state-dir]" >&2; exit 1; }
cmd="${1:-}"; shift || true
state_dir="${1:-}"
compose_file="$(dirname "$0")/noite-publish-gate.compose.yml"
seed="$(dirname "$0")/noite-data-seed.sh"
fixture_dir="$(dirname "$0")/noite-data-fixture"

case "$cmd" in
  up)
    [ -n "${OUTER_NOITE_PUBLISH_GATE_IMAGE:-}" ] || {
      echo "OUTER_NOITE_PUBLISH_GATE_IMAGE must be the exact tag+digest of the green Noite image" >&2
      exit 1
    }
    api_port=8080
    if ss -ltn "sport = :$api_port" 2>/dev/null | grep -q LISTEN; then
      echo "port $api_port is busy; stop the other Noite stack first (the API port is fixed)" >&2
      exit 1
    fi
    edge_port="${NOITE_PUBLISH_EDGE_PORT:-19081}"
    store_port="${NOITE_PUBLISH_STORE_PORT:-19001}"
    gate_port="${NOITE_PUBLISH_GATE_PORT:-19082}"
    base_domain="${NOITE_PUBLISH_BASE_DOMAIN:-noite.localhost}"
    project="outer-noite-gate-$$"
    if [ -z "$state_dir" ]; then
      state_dir="${OUTER_NOITE_PUBLISH_STATE_DIR:-$(mktemp -d "/tmp/outer-noite-gate-XXXXXX")}"
    fi
    mkdir -p "$state_dir"
    chmod 700 "$state_dir"
    secret="$(od -An -N32 -tx1 /dev/urandom | tr -d ' \n')"
    [ "${#secret}" -eq 64 ] || { echo "could not generate the gate secret" >&2; exit 1; }
    owner="$(id -u)"
    printf '%s\n' "$project" > "$state_dir/compose-project"
    export COMPOSE_PROJECT_NAME="$project"
    export OUTER_NOITE_PUBLISH_GATE_IMAGE
    export OUTER_PUBLISH_GATE_SECRET="$secret"
    unset NOITE_PUBLISH_GATE_URL NOITE_PUBLISH_GATE_SECRET
    export NOITE_PUBLISH_TRUSTED_UID="$owner"
    export NOITE_PUBLISH_EDGE_PORT="$edge_port"
    export NOITE_PUBLISH_STORE_PORT="$store_port"
    export NOITE_PUBLISH_GATE_PORT="$gate_port"
    export NOITE_PUBLISH_BASE_DOMAIN="$base_domain"
    compose=(docker compose -p "$project" -f "$compose_file")

    cleanup() {
      if [ "${KEEP_FIXTURE:-0}" != 1 ]; then
        COMPOSE_PROJECT_NAME="$project" OUTER_NOITE_PUBLISH_GATE_IMAGE="${OUTER_NOITE_PUBLISH_GATE_IMAGE:-unused}" \
          NOITE_PUBLISH_TRUSTED_UID="$owner" OUTER_PUBLISH_GATE_SECRET="$secret" \
          docker compose -p "$project" -f "$compose_file" down -v --remove-orphans >/dev/null 2>&1 || true
        rm -rf "$state_dir"
      else
        echo "kept: $state_dir (docker compose -p $project -f $compose_file down -v)" >&2
      fi
    }
    trap cleanup EXIT

    "${compose[@]}" up -d
    ready=0
    for _ in $(seq 1 90); do
      if curl -fsS "http://127.0.0.1:${api_port}/ready" >/dev/null; then ready=1; break; fi
      sleep 5
    done
    if [ "$ready" != 1 ]; then
      echo "noite never became ready" >&2
      "${compose[@]}" logs noite | tail -80 >&2
      exit 1
    fi

    principal_json=$("${compose[@]}" exec -T noite noite-runner admin principal create --kind service --display "outer-gate-ci")
    principal_id=$(printf '%s\n' "$principal_json" | sed -n 's/.*"principal_id": "\([^"]*\)".*/\1/p')
    [ -n "$principal_id" ] || { printf '%s\n' "$principal_json" >&2; exit 1; }
    grant_json=$("${compose[@]}" exec -T noite noite-runner admin grant create \
      --principal "$principal_id" \
      --scope instance:projects --scope instance:limits --scope instance:state \
      --scope instance:domains --scope instance:usage --scope instance:grants \
      --scope instance:audit \
      --instance --ttl-secs 7200 --label outer-gate-ci)
    bearer=$(printf '%s\n' "$grant_json" | sed -n 's/.*"bearer": "\([^"]*\)".*/\1/p')
    [ -n "$bearer" ] || { echo "grant create printed no bearer (output suppressed)" >&2; exit 1; }
    grant_file="$state_dir/grant"
    umask 077
    printf '%s' "$bearer" > "$grant_file"
    chmod 600 "$grant_file"

    seed_out=$("$seed" "http://127.0.0.1:${api_port}" "$grant_file" "$fixture_dir")
    project_id=$(printf '%s\n' "$seed_out" | sed -n 's/^OUTER_NOITE_DATA_PROJECT=//p')
    slug=$(printf '%s\n' "$seed_out" | sed -n 's/^OUTER_NOITE_DATA_SLUG=//p')
    if [ -z "$project_id" ] || [ -z "$slug" ]; then
      echo "seed produced no project" >&2
      exit 1
    fi

    # The seeded app must already serve through the external edge on its
    # tenant host before the test's gated deploys.
    host="$slug.$base_domain"
    served=0
    for _ in $(seq 1 60); do
      code=$(curl -s -o /dev/null -w '%{http_code}' -H "Host: $host" "http://127.0.0.1:${edge_port}/" || true)
      if [ "$code" = 200 ]; then served=1; break; fi
      sleep 2
    done
    [ "$served" = 1 ] || { echo "seeded app never served through the edge (last $code)" >&2; "${compose[@]}" logs noite | tail -80 >&2; exit 1; }

    # Recreate only Noite, keeping its data volume, with the hook armed and
    # ON_ERROR=deny. The seed already activated, so this container serves v1
    # while every later deploy is gated.
    export NOITE_PUBLISH_GATE_URL="http://127.0.0.1:${gate_port}/v1/publish-gate"
    export NOITE_PUBLISH_GATE_SECRET="$secret"
    "${compose[@]}" up -d --no-deps --force-recreate noite
    ready=0
    for _ in $(seq 1 90); do
      if curl -fsS "http://127.0.0.1:${api_port}/ready" >/dev/null; then ready=1; break; fi
      sleep 5
    done
    [ "$ready" = 1 ] || { echo "Noite did not return ready with the gate armed" >&2; "${compose[@]}" logs noite | tail -80 >&2; exit 1; }
    served=0
    for _ in $(seq 1 30); do
      code=$(curl -s -o /dev/null -w '%{http_code}' -H "Host: $host" "http://127.0.0.1:${edge_port}/" || true)
      if [ "$code" = 200 ]; then served=1; break; fi
      sleep 2
    done
    [ "$served" = 1 ] || { echo "v1 stopped serving after the hook recreate (last $code)" >&2; exit 1; }

    cat > "$state_dir/fixture.env" <<ENV
OUTER_NOITE_PUBLISH_GATE_FIXTURE=1
OUTER_NOITE_PUBLISH_GATE_REQUIRED=1
OUTER_PUBLISH_GATE_LISTEN=127.0.0.1:$gate_port
OUTER_PUBLISH_GATE_SECRET=$secret
OUTER_NOITE_PUBLISH_API=http://127.0.0.1:$api_port
OUTER_NOITE_PUBLISH_GRANT_FILE=$grant_file
OUTER_NOITE_PUBLISH_PROJECT=$project_id
OUTER_NOITE_PUBLISH_SLUG=$slug
OUTER_NOITE_PUBLISH_HOST=$host
OUTER_NOITE_PUBLISH_EDGE=http://127.0.0.1:$edge_port
OUTER_NOITE_PUBLISH_BASE_DOMAIN=$base_domain
ENV
    chmod 600 "$state_dir/fixture.env"
    trap - EXIT
    echo "fixture ready: $state_dir"
    echo "source $state_dir/fixture.env"
    echo "down: $0 down $state_dir"
    ;;
  down)
    if [ -z "$state_dir" ] || [ ! -f "$state_dir/fixture.env" ]; then
      usage
    fi
    project=$(cat "$state_dir/compose-project" 2>/dev/null || true)
    [ -n "$project" ] || project=$(basename "$state_dir")
    COMPOSE_PROJECT_NAME="$project" \
      OUTER_NOITE_PUBLISH_GATE_IMAGE="${OUTER_NOITE_PUBLISH_GATE_IMAGE:-ghcr.io/ryuzcorp/noite:unused}" \
      NOITE_PUBLISH_TRUSTED_UID="$(id -u)" \
      OUTER_PUBLISH_GATE_SECRET="$(sed -n 's/^OUTER_PUBLISH_GATE_SECRET=//p' "$state_dir/fixture.env")" \
      docker compose -p "$project" -f "$compose_file" down -v --remove-orphans >/dev/null 2>&1 || true
    rm -rf "$state_dir"
    ;;
  *) usage ;;
esac
