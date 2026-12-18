# Full Noite Managed Cloud instance on outer-vps

> Production uses the reviewed multi-architecture digest in
> `deploy/noite.compose.yaml`. Every tenant fleet app listener binds
> `127.0.0.1:<port>`. No control-plane listener is published on a host
> interface; the host Cloudflare Tunnel is the only ingress.

This is the production instance of stack spec §4.1: one independent Noite
platform (`outer-noite`) on the Outer host with its own data, full platform
surfaces, a loopback service API, the loopback edge, and two trusted edge
callers. Noite is a complete platform instance:

- public `api.<base>`, `git.<base>` and `id.<base>` hosts are routed through
  the host Tunnel's `*.outer.now` wildcard to Noite's loopback edge
  (`127.0.0.1:8091`);
- tenant app hosts (`<slug>.<base>`) and custom domains use the same edge
  route, with Outer's signed edge-auth decision gate;
- the Noite console at `https://app.noite.now` connects to the public
  platform hosts; the instance's projects (including Outer's apps, which are
  projects under the `outer` service principal/managed tenant) are visible
  there to the instance admin;
- Outer remains a service-principal client on the loopback `/api/v1` service
  API (`127.0.0.1:8080`) with its long-lived service grant and short-lived
  per-action project grants (`deploy/NOITE.md`);
- sandboxes are off on this instance (`NOITE_SANDBOX=0`, no host engine
  socket); ordinary builds do not need a daemon;
- no `ports:`, dashboard container, Docker socket or Outer data volume is
  added here. `deploy/noite.compose.yaml` is not used by
  `deploy/release.sh`.

Never float the tag. A pin bump requires review and the host checks below.

## What this stack is allowed to do

| Plane | Bind | Exposure |
|---|---|---|
| Runner `/api/v1` service API | `127.0.0.1:8080` | host loopback only, for Outer and the operator |
| Noite edge (platform + tenant host routing) | `127.0.0.1:8091` | loopback; only the trusted uids may dial it |
| Public platform hosts | via the edge | `api.<base>` (`/api/v1`, OAuth metadata), `git.<base>` (Git remotes), `id.<base>` (identity pages) |
| Tenant/custom hosts | via the edge | `<slug>.<base>`, custom domains; Outer's edge-auth gate |
| Bundled RustFS S3 | `127.0.0.1:9000` | loopback; no console |
| Caddy admin | `127.0.0.1:2019` | loopback, fixed by Noite's render; trusted-host control surface |
| Tenant fleet listeners | `127.0.0.1:<fleet port>` | reviewed; the canary inspects the actual binds |

No public **service/control-plane** listener exists: no `:80`, `:443`, public
`ports:`, runner-managed tunnel or Docker socket. Public hosts arrive through
the host's Cloudflare Tunnel (`deploy/cloudflared/config.yml`: `*.outer.now`
-> `http://127.0.0.1:8091`), preserving Host. The reviewed pin also binds
tenant fleet listeners on loopback. The host firewall stays Outer's; Noite
adds no host input firewall rule of its own, and no host-firewall change is
a permitted workaround. Live projects are admitted; the checks below remain
the admission gate for a new pin.

The cloud profile is selected by `NOITE_TENANCY=cloud` in compose. It
enables the full Noite platform surface (Noite ID/auth/OAuth, pairing,
developer MCP, Replay, Git/API) while retaining the mutual-hostility
isolation of one project uid per project, scoped store credentials and
cookie isolation. `NOITE_TUNNEL_PUBLIC_API=grants` is set on the external
ingress loopback edge so the tunnel API/Git routes are exposed for
`api.<base>`/`git.<base>`; the service API remains loopback-only for Outer.

**Exclusive nft ownership.** Noite installs the fixed host table
`inet noite`; a second Noite would replace its chain. Before starting, and
again before any cleanup, prove this project is the only Noite on the host.
The compose project name and volumes are distinct (`outer-noite`,
`outer-noite_*`), but that nft name is not parameterised.

## Disjoint identity and port map

| Resource | This stack | Outer on outer-vps |
|---|---|---|
| App/project uid range | `300000-301023` (`RUNNER_APP_UID_BASE=300000`, range 1024) | `200000-201023` |
| Cloud fleet/build uid | project uid `300000-301023` (one per project, fleets AND builds) | `200000-201023` |
| Multi/single-only defaults | fleet `10020`; build `10030-11053` (baked; not cloud tenant ids) | — |
| Trusted edge uids | `1001` (connector), `999` (cloudflared on outer-vps) | Outer currently root |
| Fleet port range | `127.0.0.1:30000-32767` (reviewed #458) | `20000-29999` |
| Compose project / volumes | `outer-noite` / `outer-noite_*` | `outer` / `outer_*` |
| Store bucket | `outer-noite` | `outer` (Outer's R2) |

`30000-32767` ends below the host ephemeral range (`32768+`). `1001`,
`10020`, `10030-11053`, `300000-301023` and `200000-201023` do not overlap.
Cloud fleets and builds run as the project uid; `10020`/`10030-11053` are
multi/single defaults and are not cloud tenant identities. Noite's own
per-project cgroup leaves are private (`cgroup: private` plus `SYS_ADMIN`
and `apparmor:unconfined`, exactly the grant Outer and the cloud fixtures
use); tenant demotion and egress nft stay on, and the scoped-credentials
provider is configured. The provider label is not a key-mint proof; the
canary preflight below checks the actual binds and keys.

## Start

Host requirements: Docker 29 with the Compose v2 plugin, cgroup v2 and the
systemd cgroup driver, AppArmor hosts must allow the `apparmor:unconfined`
lift (same as Outer), and `127.0.0.1:8080`, `:8091`, `:9000`, `:2019` plus
`30000-32767` must be free. No `:80`/`:443` and no `127.0.0.1:8788` (the
publish-gate port) is used by this stack.

Host tools used below: `docker` with `compose`, `curl`, `jq`, `openssl`,
`ss`/`ip` (iproute2), `setpriv` (util-linux), `sysctl`, `nft` (nftables), and
`sudo` for the host-nft cleanup. `gh` and `docker buildx` are needed only for a pin bump.
Both images already carry `curl` for their healthchecks. Run each checklist
block in a shell with `set -e`. Do not stop Outer for this.

Run the setup as the user that runs Docker on the VPS (root on outer-vps).
Install and fill the env file first, then run the fresh-boot preflight:

```bash
install -d -m 0700 /srv/outer-noite
install -m 0600 deploy/noite.env.example /srv/outer-noite/noite.env
"${EDITOR:-vi}" /srv/outer-noite/noite.env   # set the required values
install -m 0644 \
  deploy/noite.compose.yaml /srv/outer-noite/noite.compose.yaml
```

`deploy/noite.env.example` documents the required operator values. The
cloud profile env (`NOITE_TENANCY=cloud`, `NOITE_TUNNEL_PUBLIC_API=grants`,
`GIT_PUBLIC_BASE=https://git.<base>`, `NOITE_DASHBOARD_ORIGINS`,
`NOITE_SANDBOX=0`, loopback `RUNNER_BIND`) comes from
`deploy/noite.compose.yaml`, not the env file.

On a fresh boot (not a restart of this same project), prove the connector uid
is dedicated, the second uid belongs to cloudflared, the ports are free,
and no other Noite owns the host nft table:

```bash
uids=$(sed -n 's/^NOITE_EXTERNAL_INGRESS_UID=//p' /srv/outer-noite/noite.env)
uid=${uids%%,*}
test "$uid" = 1001 && test "$uids" = "$uid,$(id -u cloudflared)" || exit 1
getent passwd cloudflared | grep -Eq ':(/usr)?/s?bin/(nologin|false)$' || exit 1
if getent passwd "$uid" >/dev/null; then echo "uid $uid is a host login user" >&2; exit 1; fi
if getent group "$uid" >/dev/null; then echo "gid $uid is a host group" >&2; exit 1; fi
if ss -ltnH | grep -E ':(8080|8091|9000|2019)\b'; then echo "port busy" >&2; exit 1; fi
test -z "$(ss -ltnH | awk '{n=split($4,a,":"); p=a[n]+0; if (p>=30000 && p<=32767) print}')" || {
  echo "fleet port busy" >&2; exit 1; }
if sudo nft list tables | grep -E 'inet (noite|noite_gateway)'; then
  echo "another Noite nft table exists; stop" >&2; exit 1; fi
if docker ps -a --format '{{.Names}} {{.Image}}' | grep -E 'noite|outer-noite'; then
  echo "another Noite container exists; stop" >&2; exit 1; fi
```

Then:
```bash
compose=(docker compose --env-file /srv/outer-noite/noite.env \
  -f /srv/outer-noite/noite.compose.yaml)
"${compose[@]}" config -q          # parse/render only; prints no secrets
"${compose[@]}" pull               # enforces the tag+digest
"${compose[@]}" up -d
"${compose[@]}" ps                 # both services healthy
```

Environment values are operator interpolation only: the runner gets
`RUNNER_TOKEN`, `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` (mapped from
the RustFS root pair, which is what the S3 client reads); the store gets
`RUSTFS_ACCESS_KEY`/`RUSTFS_SECRET_KEY` and nothing else. Generate hex values
(`openssl rand -hex 32`); never use the repo's dev placeholders and never
print a rendered `docker compose config` that resolves them. Set
`NOITE_EDGE_AUTH_SECRET` to the same value as `OUTER_EDGE_AUTH_SECRET`.
The publish gate is separate; see `deploy/NOITE.md` for its activation order.

## Verify

Run after `up`; every check is read-only.

**Host network identity first (not a self-comparison).** `/ready` only proves
Noite's own namespace; that is tautological. Compare against the host and
Outer on the VPS:

```bash
compose=(docker compose --env-file /srv/outer-noite/noite.env \
  -f /srv/outer-noite/noite.compose.yaml)
noite_id=$("${compose[@]}" ps -q noite)
rustfs_id=$("${compose[@]}" ps -q rustfs)
test "$(docker inspect -f '{{.HostConfig.NetworkMode}}' "$noite_id")" = host
test "$(docker inspect -f '{{.HostConfig.NetworkMode}}' "$rustfs_id")" = host
ready_ns=$("${compose[@]}" exec -T noite curl -fsS http://127.0.0.1:8080/ready \
  | jq -r .edge_ingress.netns)
host_ns=$(stat -Lc %i /proc/1/ns/net)
outer_pid=$(docker inspect -f '{{.State.Pid}}' outer-outer-1)
outer_ns=$(stat -Lc %i "/proc/$outer_pid/ns/net")
test "$ready_ns" = "$host_ns"
test "$ready_ns" = "$outer_ns"
uids=$(sed -n 's/^NOITE_EXTERNAL_INGRESS_UID=//p' /srv/outer-noite/noite.env)
test "$uids" = "1001,$(id -u cloudflared)" || exit 1
if getent passwd 1001 >/dev/null; then echo "connector uid is mapped" >&2; exit 1; fi
getent passwd cloudflared | grep -Eq ':(/usr)?/s?bin/(nologin|false)$' || exit 1
if ! docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$noite_id" \
  | grep -qx 'RUNNER_BIND=127.0.0.1:8080'; then echo "RUNNER_BIND is not loopback" >&2; exit 1; fi
if ss -ltnH | awk '{n=split($4,a,":"); p=a[n]+0; if (p==8080) print $4}' \
  | grep -Ev '^127\.0\.0\.1:'; then echo "API not loopback" >&2; exit 1; fi
local_range=$(sysctl -n net.ipv4.ip_local_port_range)
test "$(printf '%s\n' "$local_range" | awk '{print $1}')" -gt 32767
```

`NetworkMode` must be exactly `host` for both services, and the three netns
inodes must match. Neither trusted uid may have a login shell, and the runner
API must be pinned to `127.0.0.1:8080` in both env and the live listener. A
bridge/private namespace or a Noite-to-itself comparison fails this gate;
`PortBindings` alone is vacuous on a non-host namespace.

1. **Readiness is 200 and names the cloud profile.**
   ```bash
   compose=(docker compose --env-file /srv/outer-noite/noite.env \
     -f /srv/outer-noite/noite.compose.yaml)
   uid=$(sed -n 's/^NOITE_EXTERNAL_INGRESS_UID=//p' /srv/outer-noite/noite.env)
   "${compose[@]}" exec -T noite curl -fsS http://127.0.0.1:8080/ready \
     | jq -e --argjson uids "[$uid]" '
       .ok == true and
       .tenancy == "cloud" and
       (. | has("hosted") | not) and
       .sandbox.enabled == false and
       .cgroups.active == true and
       (.credentials | startswith("scoped")) and
       .edge_ingress.mode == "external" and
       .edge_ingress.policy == "owner-match" and
       .edge_ingress.bind == "127.0.0.1:8091" and
       .edge_ingress.trusted_uid == $uids[0] and
       .edge_ingress.trusted_uids == $uids'
   ```
   The `cloud` profile has no `hosted` block and no refused-surface list;
   enabling the full platform does not remove the owner-match proof. This
   is the control-plane/readiness proof only. It does not prove a project
   key was minted or a fleet bind is loopback; both are separate gates below.

2. **The nft allowlist is exact.** It must accept only the configured trusted
   uids on `127.0.0.1:8091`, then reject every other uid on that exact
   address, before the loopback rejects. `/ready` fails if this is missing,
   widened or reordered; read it directly:
   ```bash
   compose=(docker compose --env-file /srv/outer-noite/noite.env \
     -f /srv/outer-noite/noite.compose.yaml)
   "${compose[@]}" exec -T noite nft list chain inet noite output
   ```
   `inet outer` and `inet outer_fw` must be unchanged.

3. **No published port, Docker socket or Outer data mount.**
   ```bash
   compose=(docker compose --env-file /srv/outer-noite/noite.env \
     -f /srv/outer-noite/noite.compose.yaml)
   "${compose[@]}" ps -q noite | xargs docker inspect \
     -f 'image={{.Config.Image}} bindings={{json .HostConfig.PortBindings}} mounts={{json .Mounts}}'
   ```
   `image` must match the compose pin, and `bindings` must be `{}`.
   Under host networking `.NetworkSettings.Ports` is empty; the image's
   `EXPOSE`d `80/tcp`/`443/tcp` appear in `.Config.ExposedPorts`, which is
   not a published port. External mode never listens there. Expect only
   the service data volumes and the shared `/run/edge-auth` directory
   on the runner. Never mount `/var/run/docker.sock` or Outer's data.

4. **Listeners are loopback only.**
   ```bash
   ss -ltnH | grep -E ':(8080|8091|9000|2019)\b'
   ```
   Every line starts `127.0.0.1:`. Nothing for those ports may show
   `0.0.0.0` or `[::]`, and `:80`/`:443` must be exactly as before.
   From another machine, `curl --max-time 3 http://<vps>:8080/ready` must
   fail.

5. **Public platform hosts route through the loopback edge.**
   Only the trusted uids may dial the edge, so run these probes as one of
   them (for example the cloudflared uid) rather than as root:
   ```bash
   edge_uid=$(id -u cloudflared)
   edge_gid=$(id -g cloudflared)
   edge_curl() {
     setpriv --reuid "$edge_uid" --regid "$edge_gid" --clear-groups \
       curl -sS --max-time 10 "$@"
   }
   base=outer.now
   edge_curl -o /dev/null -w '%{http_code}\n' -H "Host: api.$base" \
     http://127.0.0.1:8091/api/v1/openapi.json                     # 200 JSON
   edge_curl -o /dev/null -w '%{http_code}\n' -H "Host: api.$base" \
     http://127.0.0.1:8091/.well-known/oauth-authorization-server  # 200 metadata
   edge_curl -o /dev/null -w '%{http_code}\n' -H "Host: api.$base" \
     http://127.0.0.1:8091/api/v1/projects                         # 401/403, never 200
   edge_curl -o /dev/null -w '%{http_code}\n' -H "Host: id.$base" \
     http://127.0.0.1:8091/signin                                  # 200 identity page
   ```
   `api.<base>` and `git.<base>` are exposed because
   `NOITE_TUNNEL_PUBLIC_API=grants`; the old external-ingress 404 guard is
   gone. `id.<base>` serves the identity pages. Git is probed with an
   existing project slug (`/<slug>/info/refs?service=git-upload-pack`):
   it must reach the Git handler (`200`/`401`/`403`), never the old plain
   `404` guard. The `*.outer.now` Tunnel route already sends these hosts to
   the same loopback edge; no additional publish or host firewall rule is
   needed.

6. **Readiness is not authentication.** The service API must refuse an
   unauthenticated call:
   ```bash
   compose=(docker compose --env-file /srv/outer-noite/noite.env \
     -f /srv/outer-noite/noite.compose.yaml)
   "${compose[@]}" exec -T noite \
     curl -s -o /dev/null -w '%{http_code}\n' \
     http://127.0.0.1:8080/api/v1/projects
   ```
   The loopback service API expects `401` (or a policy `403`), never a
   project list; the public `api.<base>` host refuses an unauthenticated
   list the same way while still serving its metadata routes. Do not print
   or create a test bearer for this check.

7. **The console can connect.** Sign in to `https://app.noite.now` as the
   instance admin and connect this instance through the public platform
   hosts (`NOITE_BASE_DOMAIN=outer.now`, so `api.outer.now`, `git.outer.now`,
   `id.outer.now`). The instance lists its projects. Outer apps are Noite
   projects under the `outer` service principal/managed tenant (labels
   `outer.owner` and `outer.app`) and are visible there; the console is not
   a bridge to Outer's own user database.

8. **Outer is untouched.** `outer version`, `outer.now` and the host
   `cloudflared` process/config are unchanged; `docker exec outer-outer-1
   env` contains no unintended `OUTER_NOITE_*` changes. No app row exists on
   a fresh instance.

## Admission preflight: reviewed pin and synthetic canary

The reviewed pin binds every tenant fleet app listener on
`127.0.0.1:<port>` (`fleet_listen_addrs`, Noite #458 / `421a423c`). The
disposable canary is still required: it proves the actual runtime binds and
key scope, which no source pin or empty-stack readiness can.

After the pin is booted and every check above passes, permit **exactly one
isolated disposable synthetic canary** through the normal app path. It
carries no real tenant data and gets no public route.

The canary uses its own **disposable short-TTL `agent` principal**, never
Outer's service principal/grant. Keep the ids and bearer file for cleanup,
and never print the bearer:

```bash
compose=(docker compose --env-file /srv/outer-noite/noite.env \
  -f /srv/outer-noite/noite.compose.yaml)
set -euo pipefail
umask 077
principal_json=$("${compose[@]}" exec -T noite noite-runner admin principal create \
  --kind agent --display noite-canary)
principal_id=$(printf '%s\n' "$principal_json" \
  | sed -n 's/.*"principal_id": "\([^"]*\)".*/\1/p')
test -n "$principal_id"
grant_json=$("${compose[@]}" exec -T noite noite-runner admin grant create \
  --principal "$principal_id" --scope instance:projects --scope instance:grants \
  --instance --ttl-secs 900 --label noite-canary)
instance_grant_id=$(printf '%s\n' "$grant_json" \
  | sed -n 's/.*"grant_id": "\([^"]*\)".*/\1/p')
bearer=$(printf '%s\n' "$grant_json" \
  | sed -n 's/.*"bearer": "\([^"]*\)".*/\1/p')
test -n "$instance_grant_id" -a -n "$bearer"
printf '%s' "$bearer" > /srv/outer-noite/canary-grant
chmod 600 /srv/outer-noite/canary-grant
unset bearer
```

Use that bearer only for the canary's project create/delete. For the normal
app path, mint a project grant with `POST /api/v1/grants`
(`{"projectId":"<id>","scopes":["project:read","project:deploy"],"ttlSecs":900,"label":"noite-canary"}`),
write the answer to `/srv/outer-noite/canary-project-grant.json` (0600), and
keep its `grantId` as `project_grant_id` for cleanup. Never print either
bearer.

Run the listener block with `set -e`:

```bash
# The canary's serving listeners, read as a tenant uid. Empty output means
# the canary did not start; stop and diagnose, do not treat empty as a pass.
setpriv --reuid 300000 --regid 300000 --clear-groups \
  ss -ltnH | awk '{n=split($4,a,":"); p=a[n]+0; if (p>=30000 && p<=32767) print $4}' \
  | sort -u | tee /tmp/noite-canary-listeners
test -s /tmp/noite-canary-listeners
! grep -Ev '^127\.0\.0\.1:' /tmp/noite-canary-listeners

# Control listeners must also be loopback, including the runner API.
if ss -ltnH | awk '{n=split($4,a,":"); p=a[n]+0; if (p==8080||p==8091||p==9000||p==2019) print $4}' \
  | grep -Ev '^127\.0\.0\.1:'; then echo "non-loopback control listener" >&2; exit 1; fi

# One negative reachability probe from the tenant uid: the canary's fleet
# port must not answer on the host public IP. No tenant Host header and no
# retry; this is a refusal check, not a bypass reproduction.
host_ip=$(ip -4 route get 1.1.1.1 | awk '{for (i=1;i<=NF;i++) if ($i=="src") {print $(i+1); exit}}')
test -n "$host_ip"
port=$(sed -n '1p' /tmp/noite-canary-listeners | awk -F: '{print $NF}')
if setpriv --reuid 300000 --regid 300000 --clear-groups \
  curl --noproxy '*' -sS --connect-timeout 2 --max-time 2 -o /dev/null \
  "http://$host_ip:$port/"; then
  echo "canary fleet port answered on host public IP" >&2
  exit 1
fi
```

Every actual serving and control listener must be loopback-only. If any line
is `0.0.0.0`, `[::]` or a non-loopback address, or the host-public-IP probe
succeeds, stop: the pin cannot be admitted. Do not send a tenant `Host`
request to a fleet port, do not add an Outer/host firewall rule as a
substitute, and do not reproduce the cross-tenant route. Bind inspection plus
this single negative probe is the evidence.

**Scoped-key proof is not the `/ready` label.** `credentials: scoped
(rustfs)` is only the provider label; it does not prove a project key was
minted or that a fleet holds only its prefix. For the canary, mint a scoped
key and verify its allowed prefix and a denied cross-prefix read, and verify
the fleet environment holds no root key. Do not use the label as the mint
proof.

After the checks, delete the canary through the normal authenticated
project-delete path, verify its app row, fleet and data are gone, then revoke
the disposable credentials in the same shell:

```bash
compose=(docker compose --env-file /srv/outer-noite/noite.env \
  -f /srv/outer-noite/noite.compose.yaml)
set -e
"${compose[@]}" exec -T noite noite-runner admin grant revoke "$project_grant_id" || true
"${compose[@]}" exec -T noite noite-runner admin grant revoke "$instance_grant_id"
"${compose[@]}" exec -T noite noite-runner admin principal disable --principal "$principal_id"
rm -f /srv/outer-noite/canary-grant /srv/outer-noite/canary-project-grant.json
```

The canary is not a tenant move, gets no public route, and must never be
promoted to production. No Outer service principal or grant is created.

## CI canary (repeatable)

The same single-project preflight is scripted as `e2e/noite-cloud-canary.sh`
for a fresh rootful CI host with exclusive `inet noite`. The
`noite-cloud-canary` workflow runs on relevant pull requests and supports
manual dispatch, and is not a merge gate. On a fresh disposable host outside
CI, the explicit opt-in is:
`sudo env NOITE_CANARY_ALLOW_HOST_STACK=1 bash e2e/noite-cloud-canary.sh`.
The script still refuses any host not marked disposable. It pins the image
above, boots `deploy/noite.compose.yaml`, verifies the `cloud` profile and
public platform host routing (`api.<base>` metadata/auth refusal, `id.<base>`
sign-in, `git.<base>` Git handler) through the loopback edge, creates one
disposable Worker/D1 project with least-scope short-lived grants, inspects
the fleet's actual `127.0.0.1` listeners and host netns, proves the release
command's issued scoped key round-trips its own prefix, then deletes the
project and disables its principal, which atomically revokes its grants and
sessions. It is the hand-run canary above, automated on a disposable host
only; it does **not** stand in for the outer-vps host admission (Outer
netns/version/ingress comparison, Outer untouched), and it is never run
against outer-vps or noite.now.

## What this proves, and what it does not

`/ready` 200 proves the runner reconciled, the bucket answers, the isolation
self-check (uid drop, nft, live cgroups, scoped-credentials label) passed,
Caddy loaded, and the external-ingress nft owner-match chain is live. That is
the §4.1 boot requirement.

It does **not** prove:

- a project-scoped key holds only its prefix: `credentials: scoped (rustfs)`
  is a provider label; the canary/seed path must run a cross-prefix read;
- a working signed decision socket or publish gate: test them independently;
- moderation/PIN/adults policy on tenant requests (needs the edge decision
  server above);
- #455 transfer scratch/import availability (below);
- that every template class builds.

## #455 and transfer scratch

The pinned image contains the #455 scratch gate and its e2e proof:
`config.rs` parses `NOITE_TRANSFER_SCRATCH_ENDPOINT/_BUCKET/_PREFIX/_REGION`,
the credential path mints a scratch-scoped key, and an import with a
materialized D1 database is refused **HTTP 409**
`transfer_d1_scratch_not_configured` when no scratch store is configured.
This compose configures **no scratch store**, so materialized-D1 imports are
refused 409 and remain unverified here; a declared-but-never-materialized
database needs no scratch. Do not invent values or reuse `NOITE_S3_BUCKET`,
and do not use a materialized-D1 import as an acceptance check for this
stack. Configure scratch only after provisioning a dedicated non-R2 scoped
bucket with versioning never enabled and endpoint equal to `S3_ENDPOINT`;
then verify an import.

## Bootstrap

The service principal and grant are created through the container's admin
socket (`docker compose ... exec -T noite noite-runner admin ...`), following
"Bootstrap the service grant" in `deploy/NOITE.md`. Prod holds the bearer at
`/srv/outer/tls/noite-grant` (0600, `/tls` in Outer) with the seven
`instance:*` scopes; Outer's `OUTER_NOITE_API`, `OUTER_NOITE_GRANT_FILE` and
rollout gates are set in `/srv/outer/outer.env`. The edge is
`http://127.0.0.1:8091` (not `8081`) and `OUTER_NOITE_OBJECT_ENDPOINT` is
`http://127.0.0.1:9000`. The service API is loopback-only: developers use
the public `api.<base>`/`git.<base>`/`id.<base>` hosts and the console, not
this loopback endpoint.

Before routing traffic, check the decision socket is listening under
`/run/edge-auth` and `/ready` reports the exact allowed callers in
`edge_ingress.trusted_uids`. Use `NOITE_EXTERNAL_INGRESS_UID=1001,999`
on outer-vps, connector first; verify the service identities on a new host.
Check `GET /.outer/report` on a live app returns the report form with
`no-store`, not app content or a 404. This route uses the signed decision
hook and must not reach a fleet.

## Stop, remove and roll back

```bash
compose=(docker compose --env-file /srv/outer-noite/noite.env \
  -f /srv/outer-noite/noite.compose.yaml)
"${compose[@]}" down              # keeps the two named volumes
"${compose[@]}" down -v           # empty stack only: destroys runner SQLite + store
docker ps -a --filter label=com.docker.compose.project=outer-noite
docker volume ls --filter label=com.docker.compose.project=outer-noite
```

Host networking puts Noite's nft table in the host namespace, where it can
outlive the container. **Before deleting anything, prove exclusive Noite host
nft ownership**; the fixed table name is not an ownership marker. After this
stack is fully down:

```bash
# Must be empty, or show only this project's already-stopped containers.
docker ps -a --format '{{.Names}} {{.Image}}' | grep -E 'noite|outer-noite'
# Must match exactly this project.
docker ps -a --filter label=com.docker.compose.project=outer-noite \
  --format '{{.Names}} {{.Status}}'
# Inspect the table: its trusted uid and edge bind must be this stack's.
sudo nft -a list table inet noite
```

Only when no other Noite container/project exists may you remove the tables
this stack created:

```bash
sudo nft delete table inet noite 2>/dev/null || true
sudo nft delete table inet noite_gateway 2>/dev/null || true
```

If another Noite exists or the table's uid/bind does not match this stack,
**stop**: do not delete it and do not add a host firewall rule to work
around the shared name. Remove only this project's own `/srv/outer-noite`
and volumes.

Then re-check `ss -ltnH` has none of `8080|8091|9000|2019` and no tenant
fleet port `30000-32767`, Outer's version and `outer.now` are unchanged, and
`/srv/outer-noite` is gone. `down -v` is safe only while the stack has no app
rows or grants; once any project exists, removal is a data-loss action and
needs the migration/backup plan, not this file.

## Pin bump

The tag alone floats; pin both. `deploy/noite.pin` is the single source of
truth; `scripts/check-pins.sh` verifies `deploy/noite.compose.yaml`,
`e2e/noite-contract.compose.yml` and `.github/workflows/ci.yml` match it
byte-for-byte. The edge/publish-gate/app fixtures pass their exact image ref
through their own env vars and must be bumped with the same reviewed digest.
For a reviewed pin, use the reviewed commit SHA rather than whatever
`origin/main` is now. From a Noite checkout:

```bash
git fetch origin
reviewed=<reviewed commit SHA>
sha=$(git rev-parse "$reviewed^{commit}")
run=$(gh api \
  "repos/ryuzcorp/noite/actions/workflows/images.yml/runs?branch=main&event=push&head_sha=$sha&per_page=1" \
  --jq '.workflow_runs[0] | select(.status=="completed" and .conclusion=="success") | .id')
test -n "$run"
tag=${sha:0:7}
digest=$(docker buildx imagetools inspect "ghcr.io/ryuzcorp/noite:$tag" \
  --format '{{json .Manifest.digest}}' | tr -d '"')
printf 'ghcr.io/ryuzcorp/noite:%s@%s\n' "$tag" "$digest"
```

A green `images.yml` run alone is **not** sufficient: review the source
change against this runbook's host checks (cloud profile, public host routing,
loopback binds, owner-match proof) before admitting it. Update the pin in
`deploy/noite.pin`, every compose/CI occurrence, rerun `scripts/check-pins.sh`
and the canary on a disposable host, then sync the host copy with
`deploy/sync-noite-instance.sh <ssh-target>` and follow the checks above.
Never pin the floating `alpha`/`edge` tag, and never use an isolated
private-netns boot as proof of the host fleet bind. The RustFS pin moves
only when Noite's own `docker/compose.yaml` moves it.

## Master-key custody

Do not set `NOITE_MASTER_KEY` in `noite.env`. On first boot the runner
generates `<data dir>/master.key` (mode `0600`) inside the `noite-data`
volume and reuses it to encrypt sealed app secrets. Back up `master.key`
encrypted offline alongside the volume: losing or replacing it while
sealed secret rows exist fails runner boot closed instead of silently
generating a new key (see `deploy/noite.env.example`).

## Known limits

- **Capacity** is 1024 projects, bounded by the project uid range (and the
  port range fits it at two ports each). Raising either needs a disjoint
  extension, not a smaller cap.
- **Caddy admin :2019** is loopback but reachable by any host-local uid; it
  is a trusted-host control surface, not a tenant one.
- **No engine**: no Docker socket is mounted and `NOITE_SANDBOX=0` keeps
  sandboxes off; tenant CI container jobs have no daemon. Ordinary builds do
  not need one.
- **Loopback object store**: `S3_PUBLIC_ENDPOINT=127.0.0.1:9000` works for
  host-local consumers (Outer and the platform processes on the host);
  browser snapshot downloads need a publicly reachable store endpoint and a
  matching Outer endpoint configuration.
- **One Noite per host netns** (fixed `inet noite` table).
- **Site-bound scoped-key prefix denial** is proven by the canary, not by
  `/ready`.
- **The next pin** still needs the host checks above.
