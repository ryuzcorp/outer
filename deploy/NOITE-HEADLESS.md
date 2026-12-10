# Headless hosted Noite on outer-vps

> **BLOCKING — boot/preflight only.** The pinned image `ac7ced6` advertises
> every tenant fleet's app listener as `0.0.0.0:<fleet port>`, not loopback
> (Noite `host/supervisor.rs`). With `network_mode: host`, a tenant on the
> host's public IP can reach another project's fleet directly and bypass the
> edge, state pages, cookie isolation and rate limits. Do **not** create a
> project or deploy, enable `OUTER_NOITE_EDGE`, or move ingress until a
> separately reviewed Noite image pins those fleet listeners to
> `127.0.0.1` and this file's digest is updated. After that, the only
> permitted project is one isolated disposable synthetic canary through the
> normal app path, inspected and then deleted; never a real tenant move or
> public route. An empty stack's readiness does not prove host safety. Do not
> "fix" this with an Outer host-firewall rule, and do not reproduce the
> bypass.

This is the **boot slice** of stack spec §4.1: one independent Noite stack
(`outer-noite`) that starts on the Outer host with its own data, loopback
control plane and an inert edge authority uid. It does **not** enable
Outer's forwarding, a public ingress rule, the Cloudflare tunnel, a
dashboard, sandboxes, a Docker socket, an app migration or any production
credential. `deploy/noite.compose.yaml` is not used by `deploy/release.sh`.

The image is **boot-only pinned** by tag **and** digest; it is not the
loopback-listener pin:

```
ghcr.io/ryuzcorp/noite:ac7ced6@sha256:fe11a99fd1304e5a1263a4710a67e102efa341e898914ac122b8dd0515c20a6b
```

Source: `ryuzcorp/noite` main `ac7ced6dd8947c5d972979225004ebc0c0e6081a`,
`images.yml` run `48575793456` (`conclusion=success`, 2026-12-10). Do not
replace this with a floating tag; update the exact digest only when the
separately reviewed loopback fix lands (see [Pin bump](#pin-bump)).

## What this stack is allowed to do

| Plane | Bind | Exposure |
|---|---|---|
| Runner `/v2` API | `127.0.0.1:8080` | host loopback only; outer-vps has no inbound ports |
| Noite edge (tenant Host routing) | `127.0.0.1:8091` | loopback; only the trusted uid may dial it |
| Bundled RustFS S3 | `127.0.0.1:9000` | loopback; no console |
| Caddy admin | `127.0.0.1:2019` | loopback, fixed by Noite's render; trusted-host control surface |
| Tenant fleet listeners | unproven; image uses `0.0.0.0` | **BLOCKING**; no deployments admitted |

No public **control-plane** listener exists: no `:80`, `:443`, public
API/git host, tunnel, dashboard, published `ports:` or Docker socket. That
does **not** cover tenant fleet listeners, which are the open blocker. The
host firewall stays Outer's; Noite adds no host input firewall rule of its
own, and no host-firewall change is a permitted workaround for the tenant
fleet listeners.

**Exclusive nft ownership.** Noite installs the fixed host table
`inet noite`; a second Noite would replace its chain. Before starting, and
again before any cleanup, prove this project is the only Noite on the host.
The compose project name and volumes are distinct (`outer-noite`,
`outer-noite_*`), but that nft name is not parameterised.

## Disjoint identity and port map

| Resource | This stack | Outer on outer-vps |
|---|---|---|
| App/project uid range | `300000-301023` (`RUNNER_APP_UID_BASE=300000`, range 1024) | `200000-201023` |
| Build uid range | `10030-11053` (image-baked; range 1024) | — |
| Shared fleet uid/gid | `10020` | — |
| Trusted edge uid | `1001` (must be a dedicated non-login uid; verify free) | Outer currently root |
| Fleet port range | `30000-32767` reserved; actual bind unproven | `20000-29999` |
| Compose project / volumes | `outer-noite` / `outer-noite_*` | `outer` / `outer_*` |
| Store bucket | `outer-noite` | `outer` (Outer's R2) |

`30000-32767` ends below the host ephemeral range (`32768+`). `1001`,
`10020`, `10030-11053`, `300000-301023` and `200000-201023` do not overlap.
Noite's own per-project cgroup leaves are private (`cgroup: private` plus
`SYS_ADMIN` and `apparmor:unconfined`, exactly the grant Outer and the hosted
fixtures use); tenant demotion and egress nft stay on, and the scoped-credentials
provider is configured. Neither is proof of a key mint or the fleet bind; see
the preflight below.

## Start

Host requirements: Docker 29 with the Compose v2 plugin, cgroup v2 and the
systemd cgroup driver, AppArmor hosts must allow the `apparmor:unconfined`
lift (same as Outer), and `127.0.0.1:8080`, `:8091`, `:9000`, `:2019` plus
`30000-32767` must be free. No `:80`/`:443` and no `127.0.0.1:8788` (the
publish-gate port) is used by this stack.

Host tools used below: `docker` with `compose`, `curl`, `jq`, `openssl`,
`ss` (iproute2), `nft` (nftables) and `sudo` for the host-nft cleanup. `gh`
and `docker buildx` are needed only for a pin bump. Both images already carry
`curl` for their healthchecks. Do not stop Outer for this.

Run the setup as the user that runs Docker on the VPS (root on outer-vps).
Install and fill the env file first, then run the fresh-boot preflight:

```sh
install -d -m 0700 /srv/outer-noite
install -m 0600 deploy/noite.env.example /srv/outer-noite/noite.env
"${EDITOR:-vi}" /srv/outer-noite/noite.env   # set the required values
install -m 0644 \
  deploy/noite.compose.yaml /srv/outer-noite/noite.compose.yaml
```

On a fresh boot (not a restart of this same project), prove the trusted uid is
a dedicated non-login id, the ports are free, and no other Noite owns the host
nft table:

```sh
uid=$(sed -n 's/^NOITE_EXTERNAL_INGRESS_UID=//p' /srv/outer-noite/noite.env)
test -n "$uid" || { echo "set NOITE_EXTERNAL_INGRESS_UID" >&2; exit 1; }
getent passwd "$uid" >/dev/null && { echo "uid $uid is a host login user" >&2; exit 1; }
getent group "$uid" >/dev/null && { echo "gid $uid is a host group" >&2; exit 1; }
ss -ltnH | grep -E ':(8080|8091|9000|2019)\b' && { echo "port busy" >&2; exit 1; }
test -z "$(ss -ltnH | awk '{n=split($4,a,":"); p=a[n]+0; if (p>=30000 && p<=32767) print}')" || {
  echo "fleet port busy" >&2; exit 1; }
sudo nft list tables | grep -E 'inet (noite|noite_gateway)' && {
  echo "another Noite nft table exists; stop" >&2; exit 1; }
docker ps -a --format '{{.Names}} {{.Image}}' | grep -E 'noite|outer-noite' && {
  echo "another Noite container exists; stop" >&2; exit 1; }
```

Then:
```sh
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

```sh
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
```

`NetworkMode` must be exactly `host` for both services, and the three netns
inodes must match. A bridge/private namespace or a Noite-to-itself comparison
fails this gate; `PortBindings` alone is vacuous on a non-host namespace.

1. **Readiness is 200 and names the production profile.**
   ```sh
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
   ```sh
   "${compose[@]}" exec -T noite nft list chain inet noite output
   ```
   `inet outer` and `inet outer_fw` must be unchanged.

3. **No published port, socket or Outer mount.**
   ```sh
   "${compose[@]}" ps -q noite | xargs docker inspect \
     -f 'image={{.Config.Image}} bindings={{json .HostConfig.PortBindings}} mounts={{json .Mounts}}'
   ```
   `image` must be the pinned tag+digest above, and `bindings` must be `{}`. (`.NetworkSettings.Ports` may still list the
   image's `EXPOSE`d `80/tcp`/`443/tcp` with `null` bindings; exposed is not
   published, and external mode never listens there.) Mounts are only
   `outer-noite_noite-data` (and the store's `outer-noite_rustfs-data` on the
   other service); there is no `/var/run/docker.sock`, `/srv/outer` or
   `/run/edge-auth`.

4. **Listeners are loopback only.**
   ```sh
   ss -ltnH | grep -E ':(8080|8091|9000|2019)\b'
   ```
   Every line starts `127.0.0.1:`. Nothing for those ports may show
   `0.0.0.0` or `[::]`, and `:80`/`:443` must be exactly as before.
   From another machine, `curl --max-time 3 http://<vps>:8080/ready` must
   fail.

5. **Readiness is not authentication.** No service grant exists yet, so the
   API must refuse an unauthenticated call:
   ```sh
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

The pinned image binds every tenant fleet app listener to
`0.0.0.0:<port>` (`host/supervisor.rs`). **Before** a separately reviewed
Noite image changes that to `127.0.0.1:<port>` and the digest above is
updated: absolutely no project or deploy, not even a test app.

Do not make the next step circular by requiring tenant listeners before any
project can exist. After the reviewed pin is pinned and booted, and only
after the `NetworkMode`/host/Outer netns and control-listener checks above
pass, permit **exactly one isolated disposable synthetic canary** through the
normal app path. It carries no real tenant data and gets no public route.

Then inspect the canary's real listeners:

```sh
# The canary's serving/control listeners. Empty output means the canary did
# not start; stop and diagnose, do not treat empty as a pass.
ss -ltnH | awk '{n=split($4,a,":"); p=a[n]+0; if (p>=30000 && p<=32767) print $4}' \
  | sort -u | tee /tmp/noite-canary-listeners
test -s /tmp/noite-canary-listeners
! grep -Ev '^127\.0\.0\.1:' /tmp/noite-canary-listeners
ss -ltnH | awk '{n=split($4,a,":"); p=a[n]+0; if (p==8080||p==8091||p==9000||p==2019) print $4}' \
  | grep -Ev '^127\.0\.0\.1:' && { echo "non-loopback control listener" >&2; exit 1; }
```

Every actual serving and control listener must be loopback-only. If any
line is `0.0.0.0`, `[::]` or a non-loopback address, stop: the pin cannot be
admitted.

Do not send a tenant `Host` request to a fleet port and do not reproduce the
cross-tenant route. Bind inspection plus the patched image's own test (uid
`300000` cannot reach another fleet's public-IP port) is the evidence. Do not
add an Outer/host firewall rule as a substitute; that is not a tenant fence.

**Scoped-key proof is not the `/ready` label.** `credentials: scoped
(rustfs)` is only the provider label; it does not prove a project key was
minted or that a fleet holds only its prefix. For the canary, mint a scoped
key and verify its allowed prefix and a denied cross-prefix read, and verify
the fleet environment holds no root key. Do not use the label as the mint
proof.

After the checks, delete the canary, its project data and its fleet before
admitting anything else. The canary is not a tenant move, gets no public
route, and must never be promoted to production.

## Verification status (this draft)

**Static.** `docker compose --env-file <fixture> -f deploy/noite.compose.yaml
config -q` passes with a disposable non-secret fixture. An empty fixture
fails closed on every required variable; no dev default is substituted.

**Live isolated boot (2026-12-10).** The exact pinned image and the exact
compose environment were booted with one deliberate harness delta:
`network_mode: service:rustfs` instead of `network_mode: host`, under a
disposable project name. That puts Noite and RustFS in one private Docker
network namespace, mimics the shared host namespace the artifact intends,
and publishes no host port. The probes used disposable `busybox`/`alpine`
helper containers in that namespace (test-only; not part of the stack).
Observed:

- `/ready` returned 200 with `ok=true`, `tenancy="hosted"`,
  `cgroups.active=true`, `credentials="scoped (rustfs)"`,
  `sandbox.enabled=false`, `hosted.human_auth="loopback-only"`,
  `edge_ingress={mode:"external",policy:"owner-match",bind:"127.0.0.1:8091",trusted_uid:1001}`,
  `cookie_isolation.enabled=true` and `failing=[]`.
- `edge_ingress.netns` matched a helper container sharing Noite's network
  namespace, and the control-plane table showed only `127.0.0.1:8080`,
  `:8091`, `:9000` and `:2019` (plus Docker's private resolver). This probe
  did **not** inspect `30000-32767`; the harness had no tenant fleet and no
  host public IP, so it cannot prove fleet bind safety.
- The live `inet noite` output chain began with
  `meta skuid 1001 ip daddr 127.0.0.1 tcp dport 8091 accept`, then
  `ip daddr 127.0.0.1 tcp dport 8091 reject`, then the tenant ranges. A
  helper running as uid `1001` connected to `127.0.0.1:8091`; helpers as
  uid `300000` were refused at `:8091` and at `:8080`.
- Unauthenticated `/v2/projects` answered `401`.
- `HostConfig.PortBindings` was `{}` for both services; no host listener was
  added (the workstation's pre-existing `127.0.0.1:8080` stayed untouched).
- `down -v` removed both containers, both volumes and the private network;
  no project leftovers remained.

**Not run: the artifact with `network_mode: host` on outer-vps.** This
private-netns run proves the image, config, control-plane readiness, nft and
uid behavior; it is not an outer-vps host-netns deployment and it does not
prove the fleet listener binds. Still unproven until run there: the actual
fleet listeners (the blocking issue), host-public-IP reachability, `inet
noite` in the host namespace (its persistence after `down`, and coexistence
with `inet outer`/`inet outer_fw`), the actual host listener and port-free
state, RustFS binding `127.0.0.1:9000` in the host namespace, and the host's
exec/healthcheck environment. Do not report prod readiness from the isolated
run alone.

## What this proves, and what it does not

`/ready` 200 proves the runner reconciled, the bucket answers, the isolation
self-check (uid drop, nft, live cgroups, scoped-credentials label) passed, Caddy
loaded, and the external-ingress nft owner-match chain is live. That is the
§4.1 boot requirement.

It does **not** prove:

- an authenticated `/v2` transit: there is no service principal or grant in
  this slice (check 5 is the negative);
- a project-scoped key was minted or a fleet holds only its prefix:
  `credentials: scoped (rustfs)` is a provider label, not a key-mint proof;
- the tenant fleet listeners are loopback-only: the pinned image binds them
  to `0.0.0.0`, so this is the blocking stop-the-line;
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

The pinned image has the verified export/import code (#450-#454), but the
**#455 scratch-store configuration is not in this image**: there is no
`NOITE_TRANSFER_SCRATCH_*` parsing, and this compose sets none. Do not
invent the variables or reuse `NOITE_S3_BUCKET`, and do not use a
materialized-D1 import as an acceptance check for this slice: its scratch
store is unavailable/unverified here. Boot and control-plane readiness are
unaffected; tenant deploys are blocked by the fleet-listener stop-the-line
above, and imports are blocked separately by the #455 gap. Do not read
"boots" as "deploys". Test imports only after both the loopback pin and #455
land and a compose change passes #455's four settings (endpoint equal to
`S3_ENDPOINT`, a separate bucket, a safe prefix, a region); the store must be
a scoped non-R2 provider and the scratch bucket must never have had
versioning enabled.

## Bootstrap is a separate phase

This slice creates **no** principal or grant. When phase 3 is authorized,
follow "Bootstrap the service grant" in `deploy/NOITE.md` through the
container's admin socket (`docker compose ... exec -T noite noite-runner
admin ...`), keep the bearer on the host at mode 0600, and only then set
Outer's `OUTER_NOITE_API`, `OUTER_NOITE_GRANT_FILE` and dogfood list. Until
then `OUTER_NOITE_*` stays unset on Outer. When it is set, the edge is
`http://127.0.0.1:8091` (not the stale `8081` example in older notes) and
`OUTER_NOITE_OBJECT_ENDPOINT` is `http://127.0.0.1:9000`.

Enabling the edge decision server or publish gate is also a separate change:
add the `/run/edge-auth` mount plus `NOITE_EDGE_AUTH_*`, or
`NOITE_PUBLISH_GATE_*`, after the Outer side of that gate is live.
`NOITE_EXTERNAL_INGRESS_UID` must stay equal to Outer's non-root euid and
outside every range above.

## Stop, remove and roll back

```sh
"${compose[@]}" down              # keeps the two named volumes
"${compose[@]}" down -v           # empty stack only: destroys runner SQLite + store
docker ps -a --filter label=com.docker.compose.project=outer-noite
docker volume ls --filter label=com.docker.compose.project=outer-noite
```

Host networking puts Noite's nft table in the host namespace, where it can
outlive the container. **Before deleting anything, prove exclusive Noite host
nft ownership**; the fixed table name is not an ownership marker. After this
stack is fully down:

```sh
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

```sh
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

The tag alone floats; pin both. From a Noite checkout:

```sh
git fetch origin
sha=$(git rev-parse origin/main)
run=$(gh api \
  "repos/ryuzcorp/noite/actions/workflows/images.yml/runs?branch=main&event=push&head_sha=$sha&per_page=1" \
  --jq '.workflow_runs[0] | select(.status=="completed" and .conclusion=="success") | .id')
test -n "$run"
tag=${sha:0:7}
digest=$(docker buildx imagetools inspect "ghcr.io/ryuzcorp/noite:$tag" \
  --format '{{json .Manifest.digest}}' | tr -d '"')
printf 'ghcr.io/ryuzcorp/noite:%s@%s\n' "$tag" "$digest"
```

A green `images.yml` run alone is **not** sufficient: the reviewed source
must change `fleet_listen_addrs` in `apps/runner/src/host/supervisor.rs` to
bind the app listener on `127.0.0.1:<port>` (the internal listener already
is), and that change must be separately reviewed. Only then update the
`image:` line with the exact tag+digest, rerun the static compose render,
and push the docs/digest delta together. On the host, after the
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
- **The project uid range is not in `/etc/passwd`.** The image bakes the
  build range 10030-11053 and fleet 10020 only. `setuid` itself is numeric,
  but Node's `os.userInfo()` throws for a uid with no passwd entry, so a
  Node-based tenant build at uid 30000x can fail. That is pre-existing for
  the default 200000 range too; the fix is an image change that materializes
  the configured project range before relying on Node templates.
- **Caddy admin :2019** is loopback but reachable by any host-local uid; it
  is a trusted-host control surface, not a tenant one.
- **No engine**: no Docker socket is mounted, sandboxes are forced off by
  `hosted`, and tenant CI container jobs have no daemon. Ordinary builds do
  not need one.
- **One Noite per host netns** (fixed `inet noite` table).
- **Tenant fleet listeners are wildcard on this pin**, so this stack is
  boot-only; the loopback listener fix and the preflight above are required
  before any project or deploy.
