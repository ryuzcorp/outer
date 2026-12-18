#!/usr/bin/env bash
# Independent cloud Noite canary for the reviewed deploy/noite.compose.yaml
# pin (stack spec §4.1/§4.4). Boots the pinned full cloud stack on a fresh
# rootful CI host with exclusive `inet noite`, asserts the cloud profile and
# public platform host routing (api/git/id) through the loopback edge as the
# tunnel uid, creates exactly one disposable synthetic Worker/D1 project
# through the ordinary /api/v1 path with least-scope short-lived grants,
# deploys it (no public route), inspects the fleet's real listeners, proves
# the release command's actually issued scoped key round-trips its own
# prefix, then deletes the project and disables the principal (which
# atomically revokes every grant and session) before tearing down only its
# own volumes.
#
# Readiness is not the fleet/scoped-key proof: those are separate gates
# below, and a failed gate keeps the canary red. No sandbox, hostile
# cross-tenant or public-internet reachability probe runs here; the
# deployed fixture is not patched to expose env or keys.
#
# Run as root (the workflow uses sudo):
#   sudo e2e/noite-cloud-canary.sh
# Optional:
#   NOITE_CANARY_EDGE_UID=<free non-login uid>   default: first free of 1001…
#   NOITE_CANARY_ALLOW_CGROUPFS=1                accept a cgroupfs Docker
#                                                 driver on a fresh runner
#   NOITE_CANARY_ALLOW_HOST_STACK=1              allow a non-CI run on a
#                                                 disposable host
#   NOITE_CANARY_EDGE_CONTRACT_BIN=<path>        compiled noite_edge_contract
#                                                 test binary (required; the
#                                                 workflow builds it unprivileged)
# Never prints a bearer or store key.
set -Eeuo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
pin_file="$repo_root/deploy/noite.pin"
PIN=$(sed -n 's/^NOITE_IMAGE=//p' "$pin_file" | head -n1)
if [[ ! "$PIN" =~ ^ghcr\.io/ryuzcorp/noite:[^@[:space:]]+@sha256:[0-9a-f]{64}$ ]]; then
  echo "invalid or missing NOITE_IMAGE in $pin_file: '$PIN'" >&2
  exit 1
fi
readonly PIN
readonly RUSTFS_PIN='docker.io/rustfs/rustfs:1.0.5@sha256:b81d16a90ee25bd9511280127ca1471788c6e874cf0f0da759645f46b2dc1d74'
readonly BASE_DOMAIN='canary.localhost'
readonly PROJECT='outer-noite'
readonly FLEET_UID_BASE=300000
readonly FLEET_UID_RANGE=1024
readonly FLEET_PORT_LO=30000
readonly FLEET_PORT_HI=32767

compose_file="$repo_root/deploy/noite.compose.yaml"

scratch=
connector_dir=
edge_uid=
principal_id=
project_id=
slug=
deploy_id=
report_file=
project_delete_done=0
declare -a compose=()

log() { printf 'noite-cloud-canary: %s\n' "$*" >&2; }
die() { log "FAILED: $*"; exit 1; }

need_root() {
  if [ "$(id -u)" -ne 0 ]; then
    die 'run as root (the script needs setuid/nft and /proc netns reads)'
  fi
}

admission() {
  # This boots a host-network stack with its own nft table. Refuse outside
  # CI unless the caller explicitly says the host is disposable; this is the
  # rail that keeps the script off the workstation and shared hosts.
  if [ "${CI:-}" != true ] && [ "${NOITE_CANARY_ALLOW_HOST_STACK:-0}" != 1 ]; then
    die 'refusing to boot a host-network stack outside CI (set NOITE_CANARY_ALLOW_HOST_STACK=1 only on a disposable host)'
  fi
  local tool
  for tool in docker jq curl openssl ss nft setpriv stat getent sysctl; do
    command -v "$tool" >/dev/null || die "missing host tool: $tool"
  done
  docker compose version >/dev/null || die 'docker compose plugin is unavailable'

  [ "$(stat -fc %T /sys/fs/cgroup)" = cgroup2fs ] ||
    die 'host is not cgroup v2'
  local driver
  driver=$(docker info --format '{{.CgroupDriver}}' 2>/dev/null)
  if [ "$driver" != systemd ] && [ "${NOITE_CANARY_ALLOW_CGROUPFS:-0}" != 1 ]; then
    die "Docker cgroup driver is '$driver', not systemd (set NOITE_CANARY_ALLOW_CGROUPFS=1 only on a fresh runner)"
  fi

  local port line
  for port in 80 443 8080 8091 9000 2019; do
    line=$(ss -ltnH | awk -v p="$port" '{n=split($4,a,":"); if (a[n]+0==p) print $4}')
    [ -z "$line" ] || die "host port $port is already listening"
  done
  line=$(ss -ltnH | awk -v lo="$FLEET_PORT_LO" -v hi="$FLEET_PORT_HI" \
    '{n=split($4,a,":"); p=a[n]+0; if (p>=lo && p<=hi) print $4}')
  [ -z "$line" ] || die "a fleet port is already listening: $line"

  if nft list tables | grep -Eq '^table inet (noite|noite_gateway)$'; then
    die 'another Noite owns this host nft table'
  fi
  # A host with Outer's firewall is not a fresh disposable canary host; this
  # keeps the script away from outer-vps and any shared production host.
  if nft list tables | grep -Eq '^table inet (outer|outer_fw)$'; then
    die 'this host runs Outer; use a fresh disposable CI host'
  fi
  if docker ps -a --format '{{.Names}} {{.Image}}' | grep -Eq 'noite|outer-noite|outer-outer'; then
    die 'another Noite/Outer container exists on this host'
  fi

  local eph
  eph=$(sysctl -n net.ipv4.ip_local_port_range | awk '{print $1}')
  [ "$eph" -gt "$FLEET_PORT_HI" ] ||
    die "host ephemeral range starts at $eph, overlapping the fleet ports"
}

choose_edge_uid() {
  edge_uid="${NOITE_CANARY_EDGE_UID:-}"
  if [ -n "$edge_uid" ]; then
    if getent passwd "$edge_uid" >/dev/null || getent group "$edge_uid" >/dev/null; then
      die "NOITE_CANARY_EDGE_UID=$edge_uid has a passwd/group entry"
    fi
    return
  fi
  local candidate
  for candidate in 1001 1002 1003 1004 1005 4242 4343; do
    if ! getent passwd "$candidate" >/dev/null && ! getent group "$candidate" >/dev/null; then
      edge_uid=$candidate
      log "using inert edge authority uid $edge_uid"
      return
    fi
  done
  die 'no free non-login uid found; set NOITE_CANARY_EDGE_UID'
}

write_env() {
  local env_file="$scratch/noite.env"
  umask 077
  {
    printf 'NOITE_BASE_DOMAIN=%s\n' "$BASE_DOMAIN"
    printf 'NOITE_EXTERNAL_INGRESS_UID=%s\n' "$edge_uid"
    # The reviewed production pin refuses to render without the
    # signed edge-auth hook secret, and fails closed on the edge while no
    # authority answers on the socket. One fresh secret per run, shared
    # only between this private env file, the Noite container and the
    # Rust contract probe (via its 0600 env file, never argv).
    printf 'NOITE_EDGE_AUTH_SECRET=%s\n' "$(openssl rand -hex 32)"
    printf 'RUNNER_TOKEN=%s\n' "$(openssl rand -hex 32)"
    printf 'RUSTFS_ACCESS_KEY=noite%s\n' "$(openssl rand -hex 8)"
    printf 'RUSTFS_SECRET_KEY=%s\n' "$(openssl rand -hex 20)"
    printf 'AWS_REGION=us-east-1\n'
  } >"$env_file"
  chmod 600 "$env_file"

  # Scratch-only 0700 authority directory, bind-mounted over the
  # production compose's /run/edge-auth by target (same mount target replaces
  # the host /run/edge-auth entry; no real /run/edge-auth is created or
  # touched). The Rust probe runs as root and binds edge.sock here; the
  # root Noite container dials it. The directory is removed with scratch.
  mkdir -p "$scratch/edge-auth"
  chmod 700 "$scratch/edge-auth"
  {
    printf 'services:\n'
    printf '  noite:\n'
    printf '    volumes:\n'
    printf '      - %s:/run/edge-auth:ro\n' "$scratch/edge-auth"
  } >"$scratch/edge-auth-override.yaml"
  chmod 600 "$scratch/edge-auth-override.yaml"

  compose=(docker compose --project-directory "$repo_root/deploy" \
    --env-file "$env_file" -f "$compose_file" \
    -f "$scratch/edge-auth-override.yaml")
  # The unprivileged connector must not traverse the private root scratch.
  connector_dir=$(mktemp -d /tmp/noite-canary-connector.XXXXXX)
  chown "$edge_uid:$edge_uid" "$connector_dir"

  # Root-key S3 config for the post-delete purge check. Kept out of argv so
  # the store keys never appear in ps.
  local root_ak root_sk
  root_ak=$(sed -n 's/^RUSTFS_ACCESS_KEY=//p' "$env_file")
  root_sk=$(sed -n 's/^RUSTFS_SECRET_KEY=//p' "$env_file")
  {
    printf 'user = "%s:%s"\n' "$root_ak" "$root_sk"
    printf 'aws-sigv4 = "aws:amz:us-east-1:s3"\n'
  } >"$scratch/root.curl"
  chmod 600 "$scratch/root.curl"
}

render_and_start() {
  grep -Fq "image: $PIN" "$compose_file" ||
    die "deploy/noite.compose.yaml is not pinned to $PIN"
  grep -Fq "image: $RUSTFS_PIN" "$compose_file" ||
    die 'deploy/noite.compose.yaml does not pin the reviewed RustFS image'
  "${compose[@]}" config -q || die 'compose render failed'

  log 'pulling the pinned stack'
  "${compose[@]}" pull >/dev/null || die 'compose pull failed'
  "${compose[@]}" up -d || die 'compose up failed'

  local ready=0
  for _ in $(seq 1 120); do
    if curl -fsS --max-time 5 http://127.0.0.1:8080/ready >"$scratch/ready.json"; then
      ready=1
      break
    fi
    sleep 5
  done
  if [ "$ready" != 1 ]; then
    "${compose[@]}" ps >&2 || true
    if [ -s "$scratch/ready.json" ]; then
      cat "$scratch/ready.json" >&2
    fi
    die 'Noite did not become ready'
  fi
}

# `repo@digest` for a reviewed `repo:tag@digest` pin. The reviewed refs use
# registries without a port, so the last `:tag` is safely removable.
image_repo_digest() {
  local ref=${1%@*}
  printf '%s@%s' "${ref%:*}" "${1##*@}"
}

assert_image_identity() {
  local label=$1 pin=$2 container=$3
  local run_id pin_id expected digests resolved
  expected=$(image_repo_digest "$pin")

  # Docker containers carry only `.Image` (an image ID); `.RepoDigests` is an
  # image field, so every metadata read below goes through `docker image
  # inspect` on that exact running image ID.
  run_id=$(docker inspect -f '{{.Image}}' "$container")
  [ -n "$run_id" ] || die "$label container has no image id"

  # The exact pin reference must resolve to the container's image ID.
  pin_id=$(docker image inspect -f '{{.Id}}' "$pin") ||
    die "the reviewed $label image is not present after pull"
  [ "$pin_id" = "$run_id" ] || die "$label container is not the reviewed pin image"

  digests=$(docker image inspect -f '{{json .RepoDigests}}' "$run_id") ||
    die "could not read the running $label image RepoDigests"
  if grep -Fq "\"$expected\"" <<<"$digests"; then
    log "$label identity: $expected"
    return
  fi

  # A Docker representation may omit RepoDigests for a digest-only pull. The
  # equivalent content-addressed chain is the exact repo@digest reference
  # resolving to the same running image ID.
  resolved=$(docker image inspect -f '{{.Id}}' "$expected") ||
    die "$label image has neither a RepoDigests entry nor the exact $expected reference"
  [ "$resolved" = "$run_id" ] ||
    die "$label $expected resolves to $resolved, not the running image"
  log "$label identity: no RepoDigests entry; exact $expected resolves to the running image"
}

pin_and_namespace() {
  local noite_id rustfs_id mode
  noite_id=$("${compose[@]}" ps -q noite)
  rustfs_id=$("${compose[@]}" ps -q rustfs)
  [ -n "$noite_id" ] || die 'noite container is missing'
  [ -n "$rustfs_id" ] || die 'rustfs container is missing'

  mode=$(docker inspect -f '{{.HostConfig.NetworkMode}}' "$noite_id")
  [ "$mode" = host ] || die "noite NetworkMode is $mode, not host"
  mode=$(docker inspect -f '{{.HostConfig.NetworkMode}}' "$rustfs_id")
  [ "$mode" = host ] || die "rustfs NetworkMode is $mode, not host"

  assert_image_identity noite "$PIN" "$noite_id"
  assert_image_identity rustfs "$RUSTFS_PIN" "$rustfs_id"

  mode=$(docker inspect -f '{{json .HostConfig.PortBindings}}' "$noite_id")
  case "$mode" in
    '{}' | null | '') ;;
    *) die "noite publishes a port: $mode" ;;
  esac
  mode=$(docker inspect -f '{{json .HostConfig.PortBindings}}' "$rustfs_id")
  case "$mode" in
    '{}' | null | '') ;;
    *) die "rustfs publishes a port: $mode" ;;
  esac

  local ready_ns host_ns
  ready_ns=$(jq -r '.edge_ingress.netns // empty' "$scratch/ready.json")
  [ -n "$ready_ns" ] || die '/ready did not name an edge netns'
  host_ns=$(stat -Lc %i /proc/1/ns/net)
  [ "$ready_ns" = "$host_ns" ] ||
    die "Noite edge netns $ready_ns is not the host netns $host_ns"
}

readiness_gate() {
  jq -e --argjson uid "$edge_uid" '
    .ok == true and
    .tenancy == "cloud" and
    (has("hosted") | not) and
    .sandbox.enabled == false and
    .cgroups.active == true and
    (.credentials | startswith("scoped")) and
    .edge_ingress.mode == "external" and
    .edge_ingress.policy == "owner-match" and
    .edge_ingress.bind == "127.0.0.1:8091" and
    .edge_ingress.trusted_uid == $uid
  ' "$scratch/ready.json" >/dev/null || die '/ready does not name the production profile'

  local port lines
  for port in 8080 8091 9000 2019; do
    lines=$(ss -ltnH | awk -v p="$port" '{n=split($4,a,":"); if (a[n]+0==p) print $4}')
    [ -n "$lines" ] || die "control port $port is not listening"
    if grep -Ev '^127\.0\.0\.1:' <<<"$lines" >/dev/null; then
      die "control port $port is not loopback-only: $lines"
    fi
  done

  # No public HTTP surface exists: :80/:443 must not be listening at all.
  for port in 80 443; do
    lines=$(ss -ltnH | awk -v p="$port" '{n=split($4,a,":"); if (a[n]+0==p) print $4}')
    [ -z "$lines" ] || die "public HTTP port $port is listening: $lines"
  done

  local code
  code=$(curl -sS --max-time 10 -o /dev/null -w '%{http_code}' \
    http://127.0.0.1:8080/api/v1/projects)
  case "$code" in
    401 | 403) ;;
    *) die "unauthenticated /api/v1/projects answered $code" ;;
  esac
}

# Probe the public platform hosts through the loopback edge as the tunnel
# uid (the nft OUTPUT allowlist admits only that uid on :8091). A direct root
# dial is refused by the same rule; these requests exercise the public Host
# routing and prove the old external-ingress 404 guard is gone.
edge_curl() {
  setpriv --reuid "$edge_uid" --regid "$edge_uid" --clear-groups \
    curl -sS --max-time 10 "$@"
}

public_surface_gate() {
  local host code
  host="api.${BASE_DOMAIN}"
  code=$(edge_curl -o /dev/null -w '%{http_code}' \
    -H "Host: $host" http://127.0.0.1:8091/api/v1/openapi.json) ||
    die "public $host openapi probe failed"
  [ "$code" = 200 ] || die "public $host/api/v1/openapi.json answered $code"
  edge_curl -H "Host: $host" http://127.0.0.1:8091/api/v1/openapi.json |
    jq -e 'type == "object"' >/dev/null ||
    die "public $host/api/v1/openapi.json is not JSON metadata"

  code=$(edge_curl -o /dev/null -w '%{http_code}' \
    -H "Host: $host" http://127.0.0.1:8091/.well-known/oauth-authorization-server) ||
    die "public $host oauth metadata probe failed"
  [ "$code" = 200 ] || die "public $host oauth metadata answered $code"

  code=$(edge_curl -o /dev/null -w '%{http_code}' \
    -H "Host: $host" http://127.0.0.1:8091/api/v1/projects) ||
    die "public $host unauthenticated projects probe failed"
  case "$code" in
    401 | 403) ;;
    *) die "public $host/api/v1/projects must refuse an unauthenticated call (got $code, not the old 404 guard)" ;;
  esac

  host="id.${BASE_DOMAIN}"
  code=$(edge_curl -o /dev/null -w '%{http_code}' \
    -H "Host: $host" http://127.0.0.1:8091/signin) ||
    die "public $host signin probe failed"
  [ "$code" = 200 ] || die "public $host/signin answered $code"
}

public_git_gate() {
  local code
  code=$(edge_curl -o /dev/null -w '%{http_code}' \
    -H "Host: git.${BASE_DOMAIN}" \
    "http://127.0.0.1:8091/${slug}/info/refs?service=git-upload-pack") ||
    die 'public git host probe failed'
  case "$code" in
    200 | 401 | 403) ;;
    *) die "public git.${BASE_DOMAIN}/${slug}/info/refs answered $code (expected the git handler, not the old 404 guard)" ;;
  esac
}

nft_gate() {
  local chain accept others
  chain=$(nft list chain inet noite output) ||
    die 'the host has no inet noite output chain'
  accept=$(grep -E 'meta skuid [0-9]+ ip daddr 127\.0\.0\.1 tcp dport 8091 accept' \
    <<<"$chain" | head -n 1)
  [ -n "$accept" ] || die 'the nft chain has no trusted-uid :8091 accept'
  others=$(grep 'tcp dport 8091 accept' <<<"$chain" |
    grep -Ev "skuid $edge_uid( |$)" || true)
  [ -z "$others" ] || die "the nft chain accepts another uid on :8091: $others"
  grep -q 'ip daddr 127\.0\.0\.1 tcp dport 8091 reject' <<<"$chain" ||
    die 'the nft chain has no global :8091 reject'
}

bootstrap_principal() {
  local principal_json grant_json bearer
  principal_json=$("${compose[@]}" exec -T noite noite-runner admin principal create \
    --kind agent --display noite-cloud-canary) ||
    die 'principal create failed'
  principal_id=$(printf '%s' "$principal_json" | jq -r '.principal_id // empty') ||
    die 'principal create printed no id'
  [ -n "$principal_id" ] || die 'principal create printed no id'

  # Least scope for the one project: create/delete through instance:projects
  # and mint child project grants through instance:grants. 15-minute TTL.
  grant_json=$("${compose[@]}" exec -T noite noite-runner admin grant create \
    --principal "$principal_id" \
    --scope instance:projects --scope instance:grants \
    --instance --ttl-secs 900 --label noite-cloud-canary) ||
    die 'instance grant create failed'
  bearer=$(printf '%s' "$grant_json" | jq -r '.bearer // empty') ||
    die 'instance grant printed no bearer (output withheld)'
  [ -n "$bearer" ] || die 'instance grant printed no bearer'

  umask 077
  printf '%s' "$bearer" >"$scratch/instance-grant"
  chmod 600 "$scratch/instance-grant"
  {
    printf 'header = "Authorization: Bearer %s"\n' "$bearer"
  } >"$scratch/auth.curl"
  chmod 600 "$scratch/auth.curl"
  unset bearer grant_json principal_json
}

api() {
  local method=$1 path=$2 out=$3
  curl -sS --max-time 120 --config "$scratch/auth.curl" \
    -X "$method" -o "$out" -w '%{http_code}' "http://127.0.0.1:8080$path"
}

# The feature grant can expire while the ready/deploy deadlines run (600 s
# each, before this point). Mint an exact fresh, least-scope cleanup grant
# after the feature and before delete, so delete/verify never silently lose
# its credential. Minting goes through the local admin socket and does not
# depend on the feature grant. It is revoked with every other owned grant.
mint_cleanup_grant() {
  local grant_json bearer
  # One cleanup grant per run: the bearer file is the mint guard.
  [ ! -f "$scratch/cleanup-auth.curl" ] || return 0
  grant_json=$("${compose[@]}" exec -T noite noite-runner admin grant create \
    --principal "$principal_id" --scope instance:projects \
    --instance --ttl-secs 900 --label noite-cloud-canary-cleanup) || return 1
  bearer=$(printf '%s' "$grant_json" | jq -r '.bearer // empty') || return 1
  [ -n "$bearer" ] || return 1
  umask 077
  {
    printf 'header = "Authorization: Bearer %s"\n' "$bearer"
  } >"$scratch/cleanup-auth.curl"
  chmod 600 "$scratch/cleanup-auth.curl"
  unset bearer grant_json
  log 'minted a fresh cleanup grant for delete/verify'
}

cleanup_auth_file() {
  if [ -f "$scratch/cleanup-auth.curl" ]; then
    printf '%s' "$scratch/cleanup-auth.curl"
  elif [ -f "$scratch/auth.curl" ]; then
    printf '%s' "$scratch/auth.curl"
  fi
}

cleanup_api() {
  local method=$1 path=$2 out=$3 auth
  auth=$(cleanup_auth_file)
  [ -n "$auth" ] || return 1
  curl -sS --max-time 120 --config "$auth" \
    -X "$method" -o "$out" -w '%{http_code}' "http://127.0.0.1:8080$path"
}

stage_fixture() {
  local fixture="$scratch/fixture"
  mkdir -p "$fixture"
  cp -a "$repo_root/e2e/noite-data-fixture/." "$fixture/" ||
    die 'could not copy the shared data fixture'
  cp "$repo_root/e2e/noite-canary-release-probe.js" "$fixture/canary-release-probe.js" ||
    die 'could not stage the release probe'

  # A Wrangler config wins over cloudflare.config.ts in the shared fixture.
  # It declares the same Worker/D1 shape and adds the one-shot release probe
  # that holds the scoped store key; the shared fixture itself is unchanged.
  cat >"$fixture/wrangler.jsonc" <<'JSON'
{
  "name": "outer-data-fixture",
  "main": "index.ts",
  "compatibility_date": "2026-01-01",
  "release": "bun canary-release-probe.js",
  "d1_databases": [{ "binding": "DB", "database_name": "demo" }]
}
JSON
}

seed_project() {
  local fixture="$scratch/fixture" seed_out seed_err="$scratch/seed.stderr"
  seed_out=$(NOITE_SEED_REPORT_FILE="$report_file" \
    "$repo_root/e2e/noite-data-seed.sh" \
    http://127.0.0.1:8080 "$scratch/instance-grant" "$fixture" 2>"$seed_err") || {
    log 'seed failed; its last status lines follow'
    tail -n 40 "$seed_err" >&2 || true
    die 'seed/deploy failed'
  }
  tail -n 5 "$seed_err" >&2 || true

  project_id=$(sed -n 's/^OUTER_NOITE_DATA_PROJECT=//p' <<<"$seed_out")
  slug=$(sed -n 's/^OUTER_NOITE_DATA_SLUG=//p' <<<"$seed_out")
  [ -n "$project_id" ] || die 'seed printed no project id'
  [ -n "$slug" ] || die 'seed printed no slug'
  [ -s "$report_file" ] || die 'seed did not write its cleanup report'
  deploy_id=$(jq -r '.deploy_id // empty' "$report_file")
  [ -n "$deploy_id" ] || die 'seed report has no deployment id'
}

assert_one_project() {
  local code count listed
  code=$(api GET /api/v1/projects "$scratch/projects.json")
  [ "$code" = 200 ] || die "GET /api/v1/projects answered $code"
  count=$(jq -r '.projects | length' "$scratch/projects.json")
  [ "$count" = 1 ] || die "canary created $count projects, expected exactly one"
  listed=$(jq -r '.projects[0].id' "$scratch/projects.json")
  [ "$listed" = "$project_id" ] || die 'the one listed project is not the canary'
}

scoped_key_gate() {
  local code log_text expected line
  code=$(api GET "/api/v1/projects/$project_id/deployments/$deploy_id/log" "$scratch/deploy-log.json")
  [ "$code" = 200 ] || die "deployment log answered $code"
  log_text=$(jq -r '.log // empty' "$scratch/deploy-log.json")
  expected="canary-release: prefix=fleets/$slug own-roundtrip=ok root-list=denied"
  line=$(grep -o 'canary-release: .*' <<<"$log_text" | tail -n 1 || true)
  if [ "$line" != "$expected" ]; then
    # The log carries no key, so printing its tail on a mismatch is safe.
    tail -n 40 <<<"$log_text" >&2 || true
    die 'release probe did not prove the scoped key (readiness is not this proof)'
  fi
}

fleet_listener_gate() {
  local line addr uid port pid ns host_ns cgroup_path
  host_ns=$(stat -Lc %i /proc/1/ns/net)

  local checked=0
  while read -r line; do
    [ -n "$line" ] || continue
    addr=$(awk '{print $4}' <<<"$line")
    uid=$(grep -o 'uid:[0-9]*' <<<"$line" | head -n 1 | cut -d: -f2 || true)
    port=$(awk '{n=split($4,a,":"); print a[n]+0}' <<<"$line")
    [ -n "$uid" ] || continue
    [ "$uid" -ge "$FLEET_UID_BASE" ] || continue
    [ "$uid" -lt $((FLEET_UID_BASE + FLEET_UID_RANGE)) ] || continue
    if [ "$port" -lt "$FLEET_PORT_LO" ] || [ "$port" -gt "$FLEET_PORT_HI" ]; then
      continue
    fi

    checked=$((checked + 1))
    case "$addr" in
      127.0.0.1:*) ;;
      *) die "fleet listener is not loopback: $line" ;;
    esac
    pid=$(grep -o 'pid=[0-9]*' <<<"$line" | head -n 1 | cut -d= -f2 || true)
    [ -n "$pid" ] || die "fleet listener has no pid: $line"
    ns=$(stat -Lc %i "/proc/$pid/ns/net")
    [ "$ns" = "$host_ns" ] || die "fleet pid $pid is not in the host netns"
    [ "$(stat -c %u "/proc/$pid")" = "$uid" ] ||
      die "fleet pid $pid does not run as its reported uid"
    # Tie the actual listener PID to the synthetic project's own cgroup leaf
    # (`host::cgroups::fleet_dir_name` leaves a DNS slug unchanged). The
    # leaf may carry Cello child groups, so match the fleet segment, not just
    # the last component.
    cgroup_path=$(sed -n 's/^0::\(.*\)$/\1/p' "/proc/$pid/cgroup")
    [ -n "$cgroup_path" ] || die "fleet pid $pid has no cgroup path"
    case "$cgroup_path" in
      */noite/"$slug" | */noite/"$slug"/*) ;;
      *) die "fleet pid $pid is not in the $slug project cgroup: $cgroup_path" ;;
    esac
  done < <(ss -ltnpeH)

  # The fleet binds its app listener and its internal control listener on
  # two loopback ports; both are tenant-uid sockets in the fleet range.
  [ "$checked" -ge 2 ] ||
    die "expected the fleet's app and control listeners, saw $checked (empty is a failure)"

  # No process may listen on a fleet port off loopback, whatever its uid.
  line=$(ss -ltnH | awk -v lo="$FLEET_PORT_LO" -v hi="$FLEET_PORT_HI" \
    '{n=split($4,a,":"); p=a[n]+0; if (p>=lo && p<=hi) print $4}' |
    grep -Ev '^127\.0\.0\.1:' || true)
  [ -z "$line" ] || die "non-loopback fleet listener: $line"
}

# The production pin fails closed until a real Outer edge authority
# answers its signed hook, so the serve proof cannot be a bare curl any
# more: it runs the ignored Rust contract probe
# (`cloud_canary_edge_auth_serve`), which boots the real authority on
# the scratch socket with an ephemeral Outer DB seeded with this run's
# actual project/slug, re-proves Noite /ready, and issues the same
# setpriv non-root requests this gate used to (GET /, the report path,
# and a PIN challenge on the challenge path). No background server and
# no fake/bypass authority lives outside that test process; when it
# exits, its socket is gone and the edge fails closed again.
#
# Fail-closed contract: no compiled binary, no env file, a nonzero exit,
# a missing harness `... ok` line, or a missing success marker all fail
# the canary. The secret travels only in the 0600 env file; the binary
# path, test name and env-file path are the only probe arguments.
write_canary_edge_env() {
  local secret
  secret=$(sed -n 's/^NOITE_EDGE_AUTH_SECRET=//p' "$scratch/noite.env")
  [ -n "$secret" ] || die 'generated env has no edge-auth secret'
  umask 077
  {
    printf 'OUTER_EDGE_AUTH_SOCKET=%s\n' "$scratch/edge-auth/edge.sock"
    printf 'OUTER_EDGE_AUTH_SECRET=%s\n' "$secret"
    printf 'OUTER_NOITE_EDGE_BASE_DOMAIN=%s\n' "$BASE_DOMAIN"
    printf 'OUTER_NOITE_EDGE_HTTP=http://127.0.0.1:8091\n'
    printf 'OUTER_NOITE_EDGE_READY=http://127.0.0.1:8080/ready\n'
    printf 'OUTER_NOITE_EDGE_API=http://127.0.0.1:8080\n'
    printf 'OUTER_NOITE_EDGE_GRANT_FILE=%s\n' "$scratch/instance-grant"
    printf 'OUTER_NOITE_EDGE_EXPECT_BIND=127.0.0.1:8091\n'
    printf 'OUTER_NOITE_EDGE_EXPECT_UID=%s\n' "$edge_uid"
    printf 'OUTER_NOITE_EDGE_EXPECT_GID=%s\n' "$edge_uid"
    printf 'OUTER_NOITE_EDGE_CONNECTOR_SOCKET=%s\n' "$connector_dir/connector.sock"
    printf 'OUTER_NOITE_EDGE_PROJECT=%s\n' "$project_id"
    printf 'OUTER_NOITE_EDGE_SLUG=%s\n' "$slug"
  } >"$scratch/canary-edge.env"
  chmod 600 "$scratch/canary-edge.env"
  unset secret
}

serve_gate() {
  local bin="${NOITE_CANARY_EDGE_CONTRACT_BIN:-}" out="$scratch/edge-contract.out"
  [[ -n "$bin" && -x "$bin" ]] ||
    die 'edge contract binary missing (NOITE_CANARY_EDGE_CONTRACT_BIN); refusing to skip the signed edge-auth probe'
  [[ -n "$project_id" && -n "$slug" ]] ||
    die 'seed did not name the project/slug for the edge-auth probe'
  write_canary_edge_env
  log 'running the real signed edge-auth probe (authority lives only inside it)'
  if ! OUTER_NOITE_EDGE_CANARY_ENV_FILE="$scratch/canary-edge.env" \
    "$bin" cloud_canary_edge_auth_serve --ignored --exact --nocapture \
    >"$out" 2>&1; then
    tail -n 60 "$out" >&2 || true
    die 'the signed edge-auth probe failed'
  fi
  grep -Fq 'test result: ok. 1 passed; 0 failed;' "$out" ||
    { tail -n 60 "$out" >&2 || true; die 'edge-auth probe did not pass exactly one test'; }
  grep -Fq "NOITE_CLOUD_CANARY_EDGE_AUTH_OK host=${slug}.${BASE_DOMAIN} project=${project_id}" "$out" ||
    { tail -n 60 "$out" >&2 || true; die 'edge-auth probe did not print its success marker'; }
  log 'signed edge-auth probe passed (serve, report and challenge paths)'
}

delete_project() {
  local code
  code=$(cleanup_api DELETE "/api/v1/projects/$project_id" "$scratch/delete.json")
  case "$code" in
    202 | 204) ;;
    *) die "project delete answered $code" ;;
  esac
  project_delete_done=1
  for _ in $(seq 1 60); do
    code=$(cleanup_api GET "/api/v1/projects/$project_id" "$scratch/gone.json")
    [ "$code" = 404 ] && return
    sleep 2
  done
  die 'deleted project is still readable after 120s'
}

fleet_listeners_present() {
  ss -ltnpeH | awk -v lo="$FLEET_UID_BASE" -v hi=$((FLEET_UID_BASE + FLEET_UID_RANGE)) \
    '{n=split($4,a,":"); p=a[n]+0; uid=""; for (j=5;j<=NF;j++) if ($j ~ /^uid:/) uid=substr($j,5);
      if (uid!="" && uid+0>=lo && uid+0<hi && p>=30000 && p<=32767) found=1}
     END{exit found?0:1}'
}

wait_fleet_gone() {
  for _ in $(seq 1 60); do
    if ! fleet_listeners_present; then
      return 0
    fi
    sleep 2
  done
  return 1
}

s3_prefix_empty() {
  local enc body keys code
  [ -n "${slug:-}" ] || return 1
  [ -f "$scratch/root.curl" ] || return 1
  enc=$(jq -rn --arg p "fleets/$slug/" '$p|@uri')
  body="$scratch/s3-list.xml"
  for _ in $(seq 1 60); do
    code=$(curl -sS --max-time 30 --config "$scratch/root.curl" \
      -o "$body" -w '%{http_code}' \
      "http://127.0.0.1:9000/outer-noite?list-type=2&prefix=$enc" 2>/dev/null || true)
    if [ "$code" = 200 ]; then
      keys=$(grep -c '<Key>' "$body" || true)
      [ "$keys" = 0 ] && return 0
    fi
    sleep 2
  done
  log "FAILED: the project store prefix is not empty after delete (last HTTP ${code:-none})"
  return 1
}

# One atomic disable of the canary-owned principal. The pinned admin
# `PrincipalDisable` marks the row disabled and revokes every live bearer
# grant and session in the same transaction (authority/session.rs
# `disable_principal`). Entitlements stay by design and this canary creates
# none; the final list must therefore be empty, and a list error fails
# closed.
disable_owned_principal() {
  local disable_json disabled grants_json live auth_code
  disable_json=$("${compose[@]}" exec -T noite noite-runner admin principal disable \
    --principal "$principal_id" 2>/dev/null) || {
    log 'FAILED: principal disable did not succeed'
    return 1
  }
  disabled=$(printf '%s' "$disable_json" | jq -r '.disabled // empty' 2>/dev/null) || return 1
  [ "$disabled" = "$principal_id" ] ||
    { log "FAILED: principal disable returned ${disabled:-no id}"; return 1; }

  grants_json=$("${compose[@]}" exec -T noite noite-runner admin grant list \
    --principal "$principal_id" 2>/dev/null) || return 1
  live=$(jq -r '[.grants[] | select(.revoked_at == null)] | length' <<<"$grants_json" 2>/dev/null) ||
    return 1
  if [ "$live" != 0 ]; then
    log "FAILED: $live grant/entitlement row(s) still unrevoked after principal disable"
    jq -r '.grants[] | select(.revoked_at == null) |
      "  live: id=\(.id) kind=\(.kind) label=\(.label)"' <<<"$grants_json" >&2 || true
    return 1
  fi

  # The response names the id; also prove the disabled state behaviorally:
  # the instance bearer that just authorized the run must now be refused.
  if [ ! -f "$scratch/auth.curl" ]; then
    log 'FAILED: no instance bearer available to verify the disabled principal'
    return 1
  fi
  auth_code=$(curl -sS --max-time 10 --config "$scratch/auth.curl" \
    -o /dev/null -w '%{http_code}' http://127.0.0.1:8080/api/v1/projects 2>/dev/null || true)
  case "$auth_code" in
    401 | 403) ;;
    *) log "FAILED: disabled principal bearer still authenticates ($auth_code)"; return 1 ;;
  esac
}

noite_running() {
  [ -n "$("${compose[@]}" ps -q noite 2>/dev/null)" ]
}

# The fixed host tables can outlive the container. Delete only this canary's
# tables, and never infer absence from a failed inspection: `nft list tables`
# is the authoritative listing, and every delete is followed by a re-list.
# An unknown/shared table is left untouched and fails cleanup closed.
cleanup_nft_tables() {
  local tables table containers has_noite has_gateway remaining
  if ! tables=$(nft list tables 2>/dev/null); then
    log 'cleanup: could not list host nft tables'
    return 1
  fi
  if grep -Fqx 'table inet noite' <<<"$tables"; then has_noite=1; else has_noite=0; fi
  if grep -Fqx 'table inet noite_gateway' <<<"$tables"; then has_gateway=1; else has_gateway=0; fi

  # Container enumeration is its own check: a failed `docker ps` is not
  # "no other Noite", and must never authorize a delete.
  if ! containers=$(docker ps -a --format '{{.Names}} {{.Image}}' 2>/dev/null); then
    log 'cleanup: could not enumerate containers'
    return 1
  fi
  if grep -Eq 'noite|outer-noite' <<<"$containers"; then
    log 'cleanup: another Noite container exists; not deleting host nft tables'
    [ "$has_noite" = 0 ] && [ "$has_gateway" = 0 ] && return 0
    return 1
  fi

  remaining=0
  if [ "$has_noite" = 1 ]; then
    if ! table=$(nft list table inet noite 2>/dev/null); then
      log 'cleanup: could not inspect inet noite'
      return 1
    fi
    # Exact same-line proof: this canary's edge uid on the loopback edge
    # tuple. A uid or tuple elsewhere in the table is not ownership.
    if grep -Eq "meta skuid ${edge_uid} ip daddr 127\\.0\\.0\\.1 tcp dport 8091 accept" <<<"$table"; then
      nft delete table inet noite 2>/dev/null || true
    else
      log "cleanup: inet noite is not this canary's; not deleting"
      return 1
    fi
  fi

  # `noite_gateway` belongs to the sandbox gateway, which this instance
  # keeps off (NOITE_SANDBOX=0). This canary cannot prove it created the
  # table, so an unexpected one is left untouched and fails cleanup.
  if [ "$has_gateway" = 1 ]; then
    log "cleanup: inet noite_gateway is not provably this canary's; not deleting"
    remaining=1
  fi

  if ! tables=$(nft list tables 2>/dev/null); then
    log 'cleanup: could not re-list host nft tables'
    return 1
  fi
  for table in 'table inet noite' 'table inet noite_gateway'; do
    if grep -Fqx "$table" <<<"$tables"; then
      log "cleanup: $table remains after delete"
      remaining=1
    fi
  done
  [ "$remaining" = 0 ]
}

cleanup_owned() {
  local failed=0
  log 'cleanup: starting'
  if [ -n "$scratch" ] && [ -f "$scratch/noite.env" ]; then
    # Best effort each step; the caller fails the run if any verification
    # here fails, so a leaked resource is never reported as success.
    if [ -z "$project_id" ] && [ -r "$report_file" ]; then
      project_id=$(jq -r '.project_id // empty' "$report_file" 2>/dev/null || true)
      slug=$(jq -r '.slug // empty' "$report_file" 2>/dev/null || true)
    fi
    if [ "$project_delete_done" = 0 ] && [ -n "$project_id" ] && noite_running; then
      if [ ! -f "$scratch/cleanup-auth.curl" ]; then
        mint_cleanup_grant ||
          log 'cleanup: could not mint a fresh cleanup grant; using the feature grant if still valid'
      fi
      local code code2
      code=$(cleanup_api DELETE "/api/v1/projects/$project_id" "$scratch/delete.json" 2>/dev/null || true)
      case "$code" in
        202 | 204) project_delete_done=1 ;;
        *) log "cleanup: project delete answered ${code:-nothing}"; failed=1 ;;
      esac
      for _ in $(seq 1 60); do
        code2=$(cleanup_api GET "/api/v1/projects/$project_id" "$scratch/gone.json" 2>/dev/null || true)
        [ "$code2" = 404 ] && break
        sleep 2
      done
      [ "$code2" = 404 ] || { log 'cleanup: project still readable'; failed=1; }
    fi

    if [ -n "$project_id" ] && ! wait_fleet_gone; then
      log 'cleanup: fleet listeners survived project delete'
      failed=1
    fi

    if [ -n "$slug" ] && [ -f "$scratch/noite.env" ] &&
      [ -f "$scratch/root.curl" ]; then
      s3_prefix_empty || failed=1
    fi

    if [ -n "$principal_id" ] && noite_running; then
      disable_owned_principal || failed=1
    fi

    # The probe's authority Drop removes its socket dir; recreate the
    # empty bind source so compose down never trips on a missing mount.
    mkdir -p "$scratch/edge-auth" 2>/dev/null || true
    chmod 700 "$scratch/edge-auth" 2>/dev/null || true
    "${compose[@]}" down -v --remove-orphans >/dev/null 2>&1 || true
    if docker ps -a --filter "label=com.docker.compose.project=$PROJECT" \
      --format '{{.Names}}' | grep -q .; then
      log 'cleanup: compose containers remain'
      failed=1
    fi
    if docker volume ls --filter "label=com.docker.compose.project=$PROJECT" \
      --format '{{.Name}}' | grep -q .; then
      log 'cleanup: compose volumes remain'
      failed=1
    fi

    cleanup_nft_tables || failed=1
  fi
  if [ -n "$connector_dir" ]; then
    rm -rf -- "$connector_dir" || failed=1
  fi
  if [ -n "$scratch" ]; then
    rm -rf "$scratch"
  fi
  log 'cleanup: finished'
  return "$failed"
}

on_exit() {
  local status=$?
  set +e
  trap - EXIT INT TERM
  cleanup_owned || status=1
  exit "$status"
}

main() {
  need_root
  admission
  choose_edge_uid

  scratch=$(mktemp -d /tmp/noite-cloud-canary.XXXXXX)
  chmod 700 "$scratch"
  report_file="$scratch/seed-report.json"
  trap on_exit EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM

  write_env
  render_and_start
  pin_and_namespace
  readiness_gate
  nft_gate
  public_surface_gate
  bootstrap_principal

  log 'seeding exactly one disposable Worker/D1 project'
  stage_fixture
  seed_project
  assert_one_project
  public_git_gate
  scoped_key_gate
  fleet_listener_gate
  serve_gate

  mint_cleanup_grant || die 'could not mint the fresh cleanup grant'
  log 'deleting the canary project through the ordinary API'
  delete_project
  wait_fleet_gone || die 'fleet listeners survived project delete'
  s3_prefix_empty || die 'project data was not purged after delete'
  log 'canary gates passed; cleanup follows'
}

main "$@"
