# Headless hosted Noite on outer-vps

> **Reviewed loopback pin; boot/canary only.** Upstream main `a6418803`
> (#458, independently reviewed at `421a423c`) binds every tenant fleet app
> listener to `127.0.0.1:<port>`. The digest below is the exact multi-arch
> index for that tag. Before any real deployment, verify host networking and
> the control plane, then run exactly one isolated disposable synthetic
> canary through the normal app path; inspect its real serving/control binds
> and scoped-key proof, then delete it. No real tenant move, public route or
> unverified production action. Do not reproduce hostile reachability or add
> a host-firewall rule.

This is the **boot/canary slice** of stack spec §4.1: one independent Noite
stack (`outer-noite`) that starts on the Outer host with its own data,
loopback control plane and an inert edge authority uid. It does **not** enable
Outer's forwarding, a public ingress rule, the Cloudflare tunnel, a
dashboard, sandboxes, a Docker socket, an app migration or any production
credential. `deploy/noite.compose.yaml` is not used by `deploy/release.sh`.

The image is pinned by tag **and** multi-arch index digest:

```
ghcr.io/ryuzcorp/noite:a641880@sha256:a7456bdf89c513677c17893c967af4bc0054cfd39bf9a6a0507292d6047b7c65
```

Source: `ryuzcorp/noite` main `a6418803258e779c3b8652fdc993272c891a7ae2`
(#458, reviewed at `421a423c`); `images.yml` run `48648594048` is green.
Never float the tag; a pin bump needs a separately reviewed loopback-listener
change (see [Pin bump](#pin-bump)).

## What this stack is allowed to do

| Plane | Bind | Exposure |
|---|---|---|
| Runner `/v2` API | `127.0.0.1:8080` | host loopback only; outer-vps has no inbound ports |
| Noite edge (tenant Host routing) | `127.0.0.1:8091` | loopback; only the trusted uid may dial it |
| Bundled RustFS S3 | `127.0.0.1:9000` | loopback; no console |
| Caddy admin | `127.0.0.1:2019` | loopback, fixed by Noite's render; trusted-host control surface |
| Tenant fleet listeners | `127.0.0.1:<fleet port>` | reviewed #458; canary inspects actual binds |

No public **control-plane** listener exists: no `:80`, `:443`, public
API/git host, tunnel, dashboard, published `ports:` or Docker socket. The
reviewed pin also binds tenant fleet listeners on loopback. The host firewall
stays Outer's; Noite adds no host input firewall rule of its own, and no
host-firewall change is a permitted workaround. Admission is still
canary-only.

**Exclusive nft ownership.** Noite installs the fixed host table
`inet noite`; a second Noite would replace its chain. Before starting, and
again before any cleanup, prove this project is the only Noite on the host.
The compose project name and volumes are distinct (`outer-noite`,
`outer-noite_*`), but that nft name is not parameterised.

## Disjoint identity and port map

| Resource | This stack | Outer on outer-vps |
|---|---|---|
| App/project uid range | `300000-301023` (`RUNNER_APP_UID_BASE=300000`, range 1024) | `200000-201023` |
| Hosted fleet/build uid | project uid `300000-301023` (one per project, fleets AND builds) | `200000-201023` |
| Multi/single-only defaults | fleet `10020`; build `10030-11053` (baked; not hosted tenant ids) | — |
| Trusted edge uid | `1001` (must be a dedicated non-login uid; verify free) | Outer currently root |
| Fleet port range | `127.0.0.1:30000-32767` (reviewed #458) | `20000-29999` |
| Compose project / volumes | `outer-noite` / `outer-noite_*` | `outer` / `outer_*` |
| Store bucket | `outer-noite` | `outer` (Outer's R2) |

`30000-32767` ends below the host ephemeral range (`32768+`). `1001`,
`10020`, `10030-11053`, `300000-301023` and `200000-201023` do not overlap.
Hosted fleets and builds run as the project uid; `10020`/`10030-11053` are
multi/single defaults and are not hosted tenant identities. Noite's own
per-project cgroup leaves are private (`cgroup: private` plus
`SYS_ADMIN` and `apparmor:unconfined`, exactly the grant Outer and the hosted
fixtures use); tenant demotion and egress nft stay on, and the
scoped-credentials provider is configured. The provider label is not a
key-mint proof; the canary preflight below checks the actual binds and keys.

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

On a fresh boot (not a restart of this same project), prove the trusted uid is
a dedicated non-login id, the ports are free, and no other Noite owns the host
nft table:

```bash
uid=$(sed -n 's/^NOITE_EXTERNAL_INGRESS_UID=//p' /srv/outer-noite/noite.env)
test -n "$uid" || { echo "set NOITE_EXTERNAL_INGRESS_UID" >&2; exit 1; }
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
print a rendered `docker compose config` that resolves them. `NOITE_EDGE_AUTH_*`
and `NOITE_PUBLISH_GATE_*` are deliberately unset and their mounts absent.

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
uid=$(sed -n 's/^NOITE_EXTERNAL_INGRESS_UID=//p' /srv/outer-noite/noite.env)
if getent passwd "$uid" >/dev/null; then echo "trusted uid $uid is a login user" >&2; exit 1; fi
if ! docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$noite_id" \
  | grep -qx 'RUNNER_BIND=127.0.0.1:8080'; then echo "RUNNER_BIND is not loopback" >&2; exit 1; fi
if ss -ltnH | awk '{n=split($4,a,":"); p=a[n]+0; if (p==8080) print $4}' \
  | grep -Ev '^127\.0\.0\.1:'; then echo "API not loopback" >&2; exit 1; fi
local_range=$(sysctl -n net.ipv4.ip_local_port_range)
test "$(printf '%s\n' "$local_range" | awk '{print $1}')" -gt 32767
```

`NetworkMode` must be exactly `host` for both services, and the three netns
inodes must match. The trusted uid must have no login entry, and the runner
API must be pinned to `127.0.0.1:8080` in both env and the live listener. A
bridge/private namespace or a Noite-to-itself comparison fails this gate;
`PortBindings` alone is vacuous on a non-host namespace.

1. **Readiness is 200 and names the production profile.**
   ```bash
   compose=(docker compose --env-file /srv/outer-noite/noite.env \
     -f /srv/outer-noite/noite.compose.yaml)
   uid=$(sed -n 's/^NOITE_EXTERNAL_INGRESS_UID=//p' /srv/outer-noite/noite.env)
   "${compose[@]}" exec -T noite curl -fsS http://127.0.0.1:8080/ready \
     | jq -e --argjson uid "$uid" '
       .ok == true and
       .tenancy == "hosted" and
       .sandbox.enabled == false and
       .cgroups.active == true and
       (.credentials | startswith("scoped")) and
       .hosted.human_auth == "loopback-only" and
       (.hosted.refused | index("sandbox") != null) and
       (.hosted.refused | index("mcp") != null) and
       .edge_ingress.mode == "external" and
       .edge_ingress.policy == "owner-match" and
       .edge_ingress.bind == "127.0.0.1:8091" and
       .edge_ingress.trusted_uid == $uid'
   ```
   This is the control-plane/readiness proof only. It does not prove a
   project key was minted or a fleet bind is loopback; both are separate
   gates below.

2. **The nft allowlist is exact.** It must accept only the configured trusted
   uid on `127.0.0.1:8091`, then reject every other uid on that exact
   address, before the loopback rejects. `/ready` fails if this is missing,
   widened or reordered; read it directly:
   ```bash
   compose=(docker compose --env-file /srv/outer-noite/noite.env \
     -f /srv/outer-noite/noite.compose.yaml)
   "${compose[@]}" exec -T noite nft list chain inet noite output
   ```
   `inet outer` and `inet outer_fw` must be unchanged.

3. **No published port, socket or Outer mount.**
   ```bash
   compose=(docker compose --env-file /srv/outer-noite/noite.env \
     -f /srv/outer-noite/noite.compose.yaml)
   "${compose[@]}" ps -q noite | xargs docker inspect \
     -f 'image={{.Config.Image}} bindings={{json .HostConfig.PortBindings}} mounts={{json .Mounts}}'
   ```
   `image` must be the pinned tag+digest above, and `bindings` must be `{}`.
   Under host networking `.NetworkSettings.Ports` is empty; the image's
   `EXPOSE`d `80/tcp`/`443/tcp` appear in `.Config.ExposedPorts`, which is
   not a published port. External mode never listens there. Mounts are only
   `outer-noite_noite-data` (and the store's `outer-noite_rustfs-data` on the
   other service); there is no `/var/run/docker.sock`, `/srv/outer` or
   `/run/edge-auth`.

4. **Listeners are loopback only.**
   ```bash
   ss -ltnH | grep -E ':(8080|8091|9000|2019)\b'
   ```
   Every line starts `127.0.0.1:`. Nothing for those ports may show
   `0.0.0.0` or `[::]`, and `:80`/`:443` must be exactly as before.
   From another machine, `curl --max-time 3 http://<vps>:8080/ready` must
   fail.

5. **Readiness is not authentication.** No service grant exists yet, so the
   API must refuse an unauthenticated call:
   ```bash
   compose=(docker compose --env-file /srv/outer-noite/noite.env \
     -f /srv/outer-noite/noite.compose.yaml)
   "${compose[@]}" exec -T noite \
     curl -s -o /dev/null -w '%{http_code}\n' \
     http://127.0.0.1:8080/v2/projects
   ```
   Expect `401` (or a policy `403`), never a project list. Do not print or
   create a test bearer for this check.

   Both outcomes are gates, not invitations: a `200` here means an
   unauthenticated control plane is reachable and live routing must stay
   off; a failed or skipped **positive** authenticated proof (below) also
   keeps live routing off. `/ready` 200 plus this expected `401` is never
   sufficient to enable `OUTER_NOITE_EDGE` or move the ingress rule.

6. **Outer is untouched.** `outer version`, `outer.now` and the host
   `cloudflared` process/config are unchanged; `docker exec outer-outer-1
   env` contains no `OUTER_NOITE_*` names. No app row exists on Noite.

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
app path, mint a project grant with `POST /v2/grants`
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

The same single-project preflight is scripted as `e2e/noite-hosted-canary.sh`
for a fresh rootful CI host with exclusive `inet noite`. The
`noite-hosted-canary` workflow runs on relevant pull requests and supports
manual dispatch, and is not a merge gate. On a fresh disposable host outside
CI, the explicit opt-in is:
`sudo env NOITE_CANARY_ALLOW_HOST_STACK=1 bash e2e/noite-hosted-canary.sh`.
The script still refuses any host not marked disposable. It pins the image
above, boots
`deploy/noite.compose.yaml`, creates one disposable Worker/D1 project with
least-scope short-lived grants, inspects the fleet's actual `127.0.0.1`
listeners and host netns, proves the release command's issued scoped key
round-trips its own prefix, then deletes the project and disables its
principal, which atomically revokes its grants and sessions. It is the
hand-run canary above, automated on a
disposable host only; it does **not** stand in for the outer-vps host
admission (Outer netns/version/ingress comparison, Outer untouched), and it
is never run against outer-vps or noite.now.

## Verification status (this draft)

**Static for the reviewed pin.** `docker compose --env-file <fixture> -f
deploy/noite.compose.yaml config -q` passes with a disposable non-secret
fixture; an empty fixture fails closed on every required variable. The image
is `a641880@sha256:a7456bdf89c513677c17893c967af4bc0054cfd39bf9a6a0507292d6047b7c65`,
matching green `images.yml` run `48648594048`
at `a6418803`; the reviewed source binds `fleet_listen_addrs` on
`127.0.0.1`. `git diff --check` is clean. No live boot or host-side check was
run for this delta.

**Historical isolated boot (2026-12-10, old pin `ac7ced6`).** Earlier, the
old image was booted with `network_mode: service:rustfs` instead of
`network_mode: host`, in a private Docker namespace, using disposable
`busybox`/`alpine` helper containers. That recorded `/ready` 200 with
`ok=true`, `tenancy="hosted"`, `cgroups.active=true`,
`credentials="scoped (rustfs)"`, `sandbox.enabled=false`,
`hosted.human_auth="loopback-only"`,
`edge_ingress={mode:"external",policy:"owner-match",bind:"127.0.0.1:8091",trusted_uid:1001}`,
`cookie_isolation.enabled=true` and `failing=[]`; the control-plane table
showed only `127.0.0.1:8080`, `:8091`, `:9000`, `:2019`; the nft chain began
with the trusted accept then the global reject; uid `1001` connected to the
edge while uid `300000` was refused at `:8091`/`:8080`; unauthenticated
`/v2/projects` was `401`; `HostConfig.PortBindings` was `{}`; and `down -v`
left no leftovers. That run had no tenant fleet and no host public IP, so it
never proved fleet bind safety and it is **not** evidence for `a641880`.

**Still not run on outer-vps.** The artifact with `network_mode: host`, the
host/Outer netns comparison, the tenant-uid listener/refusal probes, and the
single disposable synthetic canary remain to be run there. In particular,
the reviewed loopback pin is a source property, not an executed host proof;
do not report prod readiness from the old private-netns run or from the
static render.

## What this proves, and what it does not

`/ready` 200 proves the runner reconciled, the bucket answers, the isolation
self-check (uid drop, nft, live cgroups, scoped-credentials label) passed, Caddy
loaded, and the external-ingress nft owner-match chain is live. That is the
§4.1 boot requirement.

It does **not** prove:

- an authenticated `/v2` transit: this slice configures no Outer service
  principal/grant (check 5 is the negative); the canary preflight's
  disposable agent grant is separate and revoked;
- a project-scoped key was minted or a fleet holds only its prefix:
  `credentials: scoped (rustfs)` is a provider label, not a key-mint proof;
- the reviewed loopback fleet listener has been executed on this host: the
  source pin says `127.0.0.1`, but only the host canary can prove the actual
  serving binds;
- the edge-authorization Unix socket or publish gate: both are unset; no
  `/run/edge-auth` mount exists;
- Outer forwarding, a public CDN/ingress rule, or any app migration;
- #455 transfer scratch/import availability (below);
- that a tenant build works under Node: the image does not bake the
  project uid range into `/etc/passwd` (pre-existing; see Known limits).

## Enable gate (live routing)

Live routing stays disabled unless a **positive authenticated proof** passes
and is recorded. `/ready` 200 and the expected unauthenticated `401` are not
that proof. This gate also stays closed until the synthetic-canary
preflight passes and the scoped-key mint proof succeeds; a failed fleet or
key proof means no real project or deploy, not merely no routing.

At minimum, with a disposable project and a short-lived grant:

1. Mint a service/project grant through the admin socket as in
   `deploy/NOITE.md`, then call an authenticated `/v2` route (for example a
   project create/list) and get the expected success, not `401`/`403`.
2. Confirm the project's scoped key mints with its allowed prefix and a
   cross-prefix read is denied; `/ready`'s provider label is not this proof.
3. Confirm the canary's actual serving listeners are `127.0.0.1`
   (admission preflight above) and then delete the canary.
4. Confirm the edge decision server (or an equivalent explicit policy check)
   is live, and the publish gate is configured only if deploys are enabled.
5. Arm `NOITE_EDGE_AUTH_*` and `/run/edge-auth` only with the Outer side of
   that gate live; keep the trusted uid equal to Outer's non-root euid.
6. Set Outer's `OUTER_NOITE_EDGE` and `OUTER_NOITE_EDGE_TRUSTED_UID` only
   after the uid/netns proof matches; then verify one dogfood request through
   Outer and one direct dial from a non-trusted uid is refused.

If any step is missing, fails or is skipped, leave `OUTER_NOITE_EDGE` unset,
keep the ingress rule with Outer, and do not move app traffic. A failed
authenticated proof means live routing is **not** enabled; it is never a
reason to relax the check. Do not substitute a host firewall rule or a
bypass reproduction for any failed step.

## #455 and transfer scratch

The pinned image **contains the #455 scratch gate and its e2e proof**:
`config.rs` parses `NOITE_TRANSFER_SCRATCH_ENDPOINT/_BUCKET/_PREFIX/_REGION`,
the credential path mints a scratch-scoped key, and an import with a
materialized D1 database is refused **HTTP 409**
`transfer_d1_scratch_not_configured` when no scratch store is configured.
This compose configures **no scratch store**, so materialized-D1 imports are
refused 409 and remain unverified here; a declared-but-never-materialized
database needs no scratch. Do not invent values or reuse `NOITE_S3_BUCKET`,
and do not use a materialized-D1 import as an acceptance check for this
slice. Boot and control-plane readiness are unaffected; tenant deploys are
outside this canary-only slice. Configure scratch only after provisioning a
dedicated non-R2 scoped bucket with versioning never enabled and endpoint
equal to `S3_ENDPOINT`; then verify an import.

## Bootstrap is a separate phase

This slice creates **no Outer service principal or grant**. The disposable
canary preflight uses its own short-TTL `agent` principal/grant and revokes
both when the canary is deleted; it never receives Outer's service
credential. When phase 3 is authorized, follow "Bootstrap the service
grant" in `deploy/NOITE.md` through the container's admin socket
(`docker compose ... exec -T noite noite-runner admin ...`), keep the bearer
on the host at mode 0600, and only then set Outer's `OUTER_NOITE_API`,
`OUTER_NOITE_GRANT_FILE` and dogfood list. Until then `OUTER_NOITE_*` stays
unset on Outer. When it is set, the edge is `http://127.0.0.1:8091` (not the
stale `8081` example (the edge is 8091) in older notes) and `OUTER_NOITE_OBJECT_ENDPOINT` is
`http://127.0.0.1:9000`.

Enabling the edge decision server or publish gate is also a separate change:
add the `/run/edge-auth` mount plus `NOITE_EDGE_AUTH_*`, or
`NOITE_PUBLISH_GATE_*`, after the Outer side of that gate is live.
`NOITE_EXTERNAL_INGRESS_UID` must stay equal to Outer's non-root euid and
outside every range above.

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

The tag alone floats; pin both. For a reviewed pin, use the reviewed commit
SHA rather than whatever `origin/main` is now. From a Noite checkout:

```bash
git fetch origin
reviewed=<reviewed commit SHA>   # e.g. a6418803258e779c3b8652fdc993272c891a7ae2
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

A green `images.yml` run alone was **not** sufficient: the reviewed source
changed `fleet_listen_addrs` in `apps/runner/src/host/supervisor.rs` to bind
the app listener on `127.0.0.1:<port>` (the internal listener already was),
and that change was independently reviewed at `421a423c` and merged as
`a6418803`. A later pin bump needs the same review. To pin a reviewed commit,
update the `image:` line with the exact tag+digest, rerun the static compose
render, and push the docs/digest delta together. On the host, after the
`NetworkMode`/host/Outer netns and control-listener checks pass, run only the
single disposable synthetic canary preflight above through the normal app
path; inspect its real serving/control binds and scoped-key proof, then
delete it. No real tenant move, public route or unverified production action.
Never pin the floating `alpha`/`edge` tag, and never use the isolated
private-netns boot as proof of the host fleet bind. The RustFS pin moves
only when Noite's own `docker/compose.yaml` moves it.

## Known limits

- **Capacity** is 1024 projects, bounded by the project uid range (and the
  port range fits it at two ports each). Raising either needs a disjoint
  extension, not a smaller cap.
- **The hosted project uid range is not in `/etc/passwd`.** Hosted fleets
  and builds run as the project uid `300000-301023`; the image bakes only
  the multi/single fleet/build ranges 10020 and 10030-11053. `setuid` itself
  is numeric, but Node's `os.userInfo()` throws for a uid with no passwd
  entry, so a Node-based tenant build at uid 30000x can fail. The fix is an
  image change that materializes the configured project range before relying
  on Node templates.
- **Caddy admin :2019** is loopback but reachable by any host-local uid; it
  is a trusted-host control surface, not a tenant one.
- **No engine**: no Docker socket is mounted, sandboxes are forced off by
  `hosted`, and tenant CI container jobs have no daemon. Ordinary builds do
  not need one.
- **One Noite per host netns** (fixed `inet noite` table).
- **Only the disposable canary is admitted** until the host-side canary
  preflight and scoped-key proof pass; no real tenant project or route.
