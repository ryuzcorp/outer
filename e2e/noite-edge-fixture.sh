#!/usr/bin/env bash
# One-time real-wire Outer <-> Noite edge-auth fixture.
#
#   OUTER_NOITE_EDGE_IMAGE=<exact tag+digest> \
#     e2e/noite-edge-fixture.sh up [--bootstrap-only] [state-dir]
#   e2e/noite-edge-fixture.sh down <state-dir>
#
# `up` starts a disposable Noite stack (unique compose project, ports and
# volume) in the production profile (cloud tenancy, external ingress with the
# strict loopback owner allowlist), bootstraps a service grant and asserts the
# live `/ready` ingress proof. By default it then deploys
# e2e/noite-data-fixture and creates a preview target.
#
# `up --bootstrap-only` skips that separate fixture app and preview: the
# boot/ingress/service-grant setup is identical, but the instance starts with
# no projects so a product test can create the one app it owns. It writes the
# same common fixture.env fields plus OUTER_NOITE_EDGE_BOOTSTRAP_ONLY=1; the
# default mode additionally writes _PROJECT / _SLUG / _PREVIEW_HOST.
#
#   OUTER_NOITE_EDGE_FIXTURE=1
#   OUTER_EDGE_AUTH_SOCKET=<state-dir>/auth/edge.sock
#   OUTER_EDGE_AUTH_SECRET=...
#   OUTER_NOITE_EDGE_READY=<api>/ready
#   OUTER_NOITE_EDGE_API=<api>
#   OUTER_NOITE_EDGE_GRANT_FILE=<service grant file, 0600>
#   OUTER_NOITE_EDGE_EXPECT_BIND / _EXPECT_UID / _EXPECT_GID
#   OUTER_NOITE_EDGE_CONNECTOR_SOCKET=<state-dir>/connector/connector.sock
#   OUTER_NOITE_EDGE_BASE_DOMAIN / _HTTP
#
# The Rust contract test binds the socket, attests the real `/ready` proof
# and drives the probes. The authority creates `auth/` 0700 inside the
# read-only mount, so the same restart serves the direct TCP lane (test as
# the fixture uid) and the real Unix connector lane (test as root, connector
# CLI as the fixture uid). Nothing here touches prod: the compose file has no
# shared project name, port or volume, and the image is supplied, never
# defaulted or re-pinned.
set -euo pipefail

usage() {
  echo "usage: $0 up [--bootstrap-only] [state-dir] | down <state-dir>" >&2
  exit 1
}
cmd="${1:-}"; shift || true
bootstrap=0
if [ "$cmd" = up ] && [ "${1:-}" = "--bootstrap-only" ]; then
  bootstrap=1
  shift
fi
state_dir="${1:-}"
compose_file="$(dirname "$0")/noite-edge.compose.yml"
seed="$(dirname "$0")/noite-data-seed.sh"
fixture_dir="$(dirname "$0")/noite-data-fixture"

# The activation proof: `/ready` must publish the live external-ingress owner
# match in the same network namespace as this host. The contract tests
# re-attest this themselves; failing here names the blocker before the Rust
# run. Shared by the default and bootstrap-only modes.
assert_ingress_proof() {
  python3 - "$api_port" "$edge_port" "$owner" <<'PY'
import json, os, sys, urllib.request
api_port, edge_port, owner = sys.argv[1], sys.argv[2], int(sys.argv[3])
with urllib.request.urlopen(f"http://127.0.0.1:{api_port}/ready", timeout=10) as res:
    body = json.load(res)
if not body.get("ok"):
    sys.exit(f"noite /ready is not ok: {body.get('failing')}")
if body.get("tenancy") != "cloud":
    sys.exit(f"noite tenancy is {body.get('tenancy')!r}, not cloud")
proof = body.get("edge_ingress") or {}
if proof.get("mode") != "external" or proof.get("policy") != "owner-match":
    sys.exit(f"noite edge_ingress is not the external owner match: {proof}")
if proof.get("trusted_uid") != owner:
    sys.exit(f"noite trusted_uid {proof.get('trusted_uid')} != authority uid {owner}")
expected = f"127.0.0.1:{edge_port}"
if proof.get("bind") != expected:
    sys.exit(f"noite edge bind {proof.get('bind')!r} != {expected!r}")
host_netns = str(os.stat("/proc/self/ns/net").st_ino)
if proof.get("netns") != host_netns:
    sys.exit(f"noite edge netns {proof.get('netns')!r} != authority netns {host_netns!r}")
print(f"edge-fixture: ingress proof OK ({expected}, uid {owner}, netns {host_netns})", file=sys.stderr)
PY
}

# The common state both modes share. The default mode appends its seeded
# fixture app and preview hosts; bootstrap-only stops at the common fields.
write_fixture_env() {
  cat > "$state_dir/fixture.env" <<ENV
OUTER_NOITE_EDGE_FIXTURE=1
OUTER_NOITE_EDGE_REQUIRED=1
OUTER_EDGE_AUTH_SOCKET=$state_dir/auth/edge.sock
OUTER_EDGE_AUTH_SECRET=$secret
OUTER_NOITE_EDGE_BASE_DOMAIN=$base_domain
OUTER_NOITE_EDGE_HTTP=http://127.0.0.1:$edge_port
OUTER_NOITE_EDGE_READY=http://127.0.0.1:${api_port}/ready
OUTER_NOITE_EDGE_API=http://127.0.0.1:${api_port}
OUTER_NOITE_EDGE_GRANT_FILE=$grant_file
OUTER_NOITE_EDGE_EXPECT_BIND=127.0.0.1:$edge_port
OUTER_NOITE_EDGE_EXPECT_UID=$owner
OUTER_NOITE_EDGE_EXPECT_GID=$(id -g)
OUTER_NOITE_EDGE_CONNECTOR_SOCKET=$state_dir/connector/connector.sock
ENV
  if [ "$bootstrap" = 1 ]; then
    printf 'OUTER_NOITE_EDGE_BOOTSTRAP_ONLY=1\n' >> "$state_dir/fixture.env"
  else
    cat >> "$state_dir/fixture.env" <<ENV
OUTER_NOITE_EDGE_PROJECT=$project_id
OUTER_NOITE_EDGE_SLUG=$slug
OUTER_NOITE_EDGE_PREVIEW_HOST=$preview_host
ENV
  fi
  chmod 600 "$state_dir/fixture.env"
}

case "$cmd" in
  up)
    [ -n "${OUTER_NOITE_EDGE_IMAGE:-}" ] || {
      echo "OUTER_NOITE_EDGE_IMAGE must be the exact tag+digest of the green Noite image" >&2
      exit 1
    }
    # Noite hardcodes the Caddy API upstream at loopback 8080; keep the
    # fixture there (loopback-only under host networking). Refuse a busy
    # port rather than probing the wrong stack.
    api_port=8080
    if ss -ltn "sport = :$api_port" 2>/dev/null | grep -q LISTEN; then
      echo "port $api_port is busy; stop the other Noite stack first (the API port is fixed)" >&2
      exit 1
    fi
    edge_port="${NOITE_EDGE_PORT:-19080}"
    store_port="${OUTER_NOITE_EDGE_STORE_PORT:-19000}"
    base_domain="${NOITE_EDGE_BASE_DOMAIN:-noite.localhost}"
    project="outer-noite-edge-$$"
    if [ -z "$state_dir" ]; then
      state_dir="${OUTER_NOITE_EDGE_STATE_DIR:-$(mktemp -d "/tmp/outer-noite-edge-XXXXXX")}"
    fi
    mkdir -p "$state_dir"
    chmod 700 "$state_dir"
    secret="$(od -An -N32 -tx1 /dev/urandom | tr -d ' \n')"
    if [ "${#secret}" -ne 64 ]; then
      echo "could not generate the hook secret" >&2
      exit 1
    fi
    owner="$(id -u)"
    printf '%s\n' "$project" > "$state_dir/compose-project"
    export COMPOSE_PROJECT_NAME="$project"
    export OUTER_EDGE_AUTH_DIR="$state_dir"
    export OUTER_EDGE_AUTH_SECRET="$secret"
    export OUTER_EDGE_AUTH_OWNER="$owner"
    export NOITE_EDGE_PORT="$edge_port"
    export NOITE_EDGE_TRUSTED_UID="$owner"
    export OUTER_NOITE_EDGE_STORE_PORT="$store_port"
    export NOITE_EDGE_BASE_DOMAIN="$base_domain"
    compose=(docker compose -p "$project" -f "$compose_file")

    cleanup() {
      if [ "${KEEP_FIXTURE:-0}" != 1 ]; then
        "${compose[@]}" down -v --remove-orphans >/dev/null 2>&1 || true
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

    principal_json=$("${compose[@]}" exec -T noite noite-runner admin principal create --kind service --display "outer-edge-ci")
    principal_id=$(printf '%s\n' "$principal_json" | sed -n 's/.*"principal_id": "\([^"]*\)".*/\1/p')
    [ -n "$principal_id" ] || { printf '%s\n' "$principal_json" >&2; exit 1; }
    grant_json=$("${compose[@]}" exec -T noite noite-runner admin grant create \
      --principal "$principal_id" \
      --scope instance:projects --scope instance:limits --scope instance:state \
      --scope instance:domains --scope instance:usage --scope instance:grants \
      --scope instance:audit \
      --instance --ttl-secs 3600 --label outer-edge-ci)
    bearer=$(printf '%s\n' "$grant_json" | sed -n 's/.*"bearer": "\([^"]*\)".*/\1/p')
    [ -n "$bearer" ] || { echo "grant create printed no bearer (output suppressed)" >&2; exit 1; }
    grant_file="$state_dir/grant"
    umask 077
    printf '%s' "$bearer" > "$grant_file"
    chmod 600 "$grant_file"

    # Bootstrap-only: the common boot/ingress/service-grant setup is done,
    # but no fixture app, preview or project exists. A product test owns the
    # one app it creates on this instance.
    if [ "$bootstrap" = 1 ]; then
      assert_ingress_proof
      write_fixture_env
      trap - EXIT
      echo "fixture ready (bootstrap-only): $state_dir"
      echo "source $state_dir/fixture.env"
      echo "down: $0 down $state_dir"
      exit 0
    fi

    seed_out=$("$seed" "http://127.0.0.1:${api_port}" "$grant_file" "$fixture_dir")
    project_id=$(printf '%s\n' "$seed_out" | sed -n 's/^OUTER_NOITE_DATA_PROJECT=//p')
    slug=$(printf '%s\n' "$seed_out" | sed -n 's/^OUTER_NOITE_DATA_SLUG=//p')
    if [ -z "$project_id" ] || [ -z "$slug" ]; then
      echo "seed produced no project" >&2
      exit 1
    fi

    preview_host=$(python3 - "$api_port" "$grant_file" "$project_id" <<'PY'
import json, sys, time, urllib.error, urllib.request
api_port, grant_file, project_id = sys.argv[1:]
api = f"http://127.0.0.1:{api_port}"
service = open(grant_file, encoding="utf-8").read().strip()

def call(method, path, token, body=None):
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(api + path, data=data, method=method, headers={
        "Authorization": f"Bearer {token}", "content-type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=60) as res:
            raw = res.read()
            return json.loads(raw) if raw else None
    except urllib.error.HTTPError as err:
        sys.exit(f"{method} {path} -> {err.code}: {err.read().decode(errors='replace')[:800]}")

# Production owns refs/heads/main, so a preview needs its own branch. One
# small commit creates it; the preview build carries main's tree plus this
# marker, and the flat canonical host is the current contract (stack spec
# §5.3).
grant = call("POST", "/api/v1/grants", service, {
    "projectId": project_id,
    "scopes": ["project:deploy", "project:preview", "project:read"],
    "ttlSecs": 900, "label": "ci:edge-preview"})
call("POST", f"/api/v1/projects/{project_id}/commits", grant["bearer"], {
    "message": "outside preview branch",
    "author": {"name": "Outer CI", "email": "ci@outer.test"},
    "ref": "refs/heads/preview",
    "puts": [{"path": "preview.txt", "content": "edge preview\n"}],
    "idempotencyKey": "edge-preview-branch"})
preview = call("POST", f"/api/v1/projects/{project_id}/previews", grant["bearer"],
               {"sourceRef": "refs/heads/preview"})
url = preview["url"]
host = url.split("://", 1)[-1].split("/", 1)[0].split(":", 1)[0]
# The challenge path runs after the non-active state page, so wait until the
# preview attempt is actually active; otherwise the probe sees the state
# page rather than the hook.
deployment_id = preview["deployment"]["id"]
ok = {"serving", "succeeded", "active", "live"}
deadline = time.time() + 600
seen = None
while time.time() < deadline:
    row = call("GET", f"/api/v1/projects/{project_id}/deployments/{deployment_id}", grant["bearer"])
    status = row.get("status")
    if status != seen:
        print(f"edge-fixture: preview {status}", file=sys.stderr)
        seen = status
    if status in ok:
        break
    if status in {"failed", "cancelled", "error"}:
        sys.exit(f"edge-fixture: preview deploy {status}")
    time.sleep(5)
else:
    sys.exit("edge-fixture: preview never became active")
print(host)
PY
    )
    [ -n "$preview_host" ] || { echo "no preview host" >&2; exit 1; }
    # Stack spec §5.3: the canonical preview host is one flat label
    # `<slug-prefix>-p-<hash8>`, so Cloudflare's one-label wildcard covers
    # it. A two-level host here means the image under test predates flat
    # previews and cannot exercise the current contract.
    case "$preview_host" in
      *."$base_domain") label="${preview_host%."$base_domain"}" ;;
      *) echo "preview host $preview_host is not under $base_domain" >&2; exit 1 ;;
    esac
    case "$label" in
      *.*|"") echo "preview host $preview_host is not one flat label" >&2; exit 1 ;;
      *-p-*) : ;;
      *) echo "preview host $preview_host has no flat -p- label" >&2; exit 1 ;;
    esac

    # The activation proof: `/ready` must publish the live external-ingress
    # owner match in the same network namespace as this host. The contract
    # test re-attests this itself; failing here names the blocker before the
    # Rust run.
    assert_ingress_proof

    # Route readiness: with the hook armed but no authority socket yet, the
    # routed preview host answers 503 (fail closed); an unknown host answers
    # 404.
    host="$preview_host"
    routed=0
    for _ in $(seq 1 60); do
      code=$(curl -s -o /dev/null -w '%{http_code}' -H "Host: $host" "http://127.0.0.1:${edge_port}/" || true)
      if [ "$code" = 503 ]; then routed=1; break; fi
      sleep 2
    done
    if [ "$routed" != 1 ]; then
      echo "host $host never routed through the edge (last $code)" >&2
      "${compose[@]}" logs noite | tail -80 >&2
      exit 1
    fi

    write_fixture_env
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
    if [ -z "$project" ]; then
      project=$(basename "$state_dir")
    fi
    # `down` still renders the file: satisfy its required vars without
    # touching the real image selection (the stack is identified by project).
    COMPOSE_PROJECT_NAME="$project" \
      OUTER_NOITE_EDGE_IMAGE="${OUTER_NOITE_EDGE_IMAGE:-ghcr.io/ryuzcorp/noite:unused}" \
      NOITE_EDGE_TRUSTED_UID="$(id -u)" \
      OUTER_EDGE_AUTH_DIR="$state_dir" \
      OUTER_EDGE_AUTH_SECRET="$(sed -n 's/^OUTER_EDGE_AUTH_SECRET=//p' "$state_dir/fixture.env")" \
      OUTER_EDGE_AUTH_OWNER="$(id -u)" \
      docker compose -p "$project" -f "$compose_file" down -v --remove-orphans >/dev/null 2>&1 || true
    rm -rf "$state_dir"
    ;;
  *)
    usage
    ;;
esac
