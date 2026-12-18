# Outer on the Noite Managed Cloud platform

Noite is a full Managed Cloud platform: it owns the runner, projects, its own
Noite ID/auth/OAuth, developer MCP, pairing/Replay, Git remotes, builds and
deploys, D1/R2/DO data, usage metering, the loopback edge and the console at
`https://app.noite.now`. Its public platform hosts `api.<base>`,
`git.<base>` and `id.<base>` are served by the same edge through the host
Cloudflare Tunnel (`deploy/NOITE-CLOUD.md`).

Outer is the commercial product on top: accounts, billing/plans, moderation,
templates, visitor access and the consumer MCP. It has no local execution
backend. Every Outer app is a Noite project (`platform='noite'`) reached over
Noite's canonical `/api/v1` API:

- **Service client:** a loopback-only API base (`OUTER_NOITE_API`, default
  `http://127.0.0.1:8080`) and one long-lived service-principal instance
  grant whose bearer lives in `OUTER_NOITE_GRANT_FILE`.
- **Per-action work:** short-lived project-scoped grants minted from that
  service grant (`POST /api/v1/grants`, TTL at most 900 s, cached until the
  real remaining expiry).
- **Identity labels:** every Outer app's project carries `outer.owner` and
  `outer.app` labels (and `outer.move` during a move). Outer's apps are
  projects under the `outer` service principal/managed tenant and are visible
  to the Noite instance admin in the console once connected.

Outer does not expose a second copy of Noite's developer surface. Direct
developers use Noite's public hosts, console and CLI/MCP; Outer's users use
Outer's console/MCP. The loopback service API is never a public platform host.

## Configure

`deploy/outer.env.example` documents the knobs; they live in
`/srv/outer/outer.env` on prod:

| Variable | Meaning |
|---|---|
| `OUTER_NOITE_API` | Noite `/api/v1` service API base on loopback (default `http://127.0.0.1:8080`). Loopback only (`127.0.0.1`, `::1`, `localhost`): anything else refuses to boot, so the service grant never travels to a remote host. Public platform hosts use the host Tunnel, not this setting. |
| `OUTER_NOITE_GRANT_FILE` | File holding only the service-grant bearer (unset: no Noite client configured). Prod: `/tls/noite-grant` in the container, i.e. `/srv/outer/tls/noite-grant` on the host (the read-only `:ro` mount). |
| `OUTER_NOITE_DOGFOOD` | Legacy rollout gate: accounts whose new apps are created on Noite (comma-separated account ids, or `*`; default empty). Production runs every app on Noite. With `*`, `outer app create` refuses every account (use MCP/console, which seed the repo and join the production deploy). |
| `OUTER_HOSTED_ONLY` | Legacy Noite-only creation gate (Outer-side; default off): `1` forces every new app onto Noite. Boot refuses without `OUTER_NOITE_GRANT_FILE`. While on, `outer app create` refuses every account — use MCP/console. |
| `OUTER_NOITE_OBJECT_ENDPOINT` | Origin (scheme, host and port) of the presigned snapshot downloads Noite returns: set it to Noite's `S3_PUBLIC_ENDPOINT`. Outer refuses a download URL from any other origin and refuses downloads entirely while unset (listing, creating and restoring snapshots still work). |
| `OUTER_NOITE_CNAME_TARGET` | Fallback CNAME target for pending custom domains (e.g. `domains.outer.now`). A Noite domain row's server `cnameTarget` (from `NOITE_CF_FALLBACK_HOST`) wins when present; this value covers rows without one. |
| `OUTER_NOITE_EDGE` | Noite's loopback edge origin for app forwarding, e.g. `http://127.0.0.1:8091`. Keep it on loopback with an explicit port. Unset fails an app request closed with 503. |
| `OUTER_NOITE_EDGE_TRUSTED_UID` | Required with `OUTER_NOITE_EDGE`: the only uid noite's owner-match guard admits to the loopback edge. Non-root and dedicated to the connector/cloudflared; a tenant/build uid must never reach the edge, or trusted `CF-Connecting-IP`/`X-Forwarded-For` attestation is spoofable. Direct TCP also requires it to equal Outer's euid; with `OUTER_NOITE_EDGE_SOCKET` it is the connector uid. |
| `OUTER_NOITE_EDGE_SOCKET` | Optional root-Outer transport: the dedicated non-root connector's Unix socket (absolute, mode 0600 in a 0700 parent the connector owns). Requires `OUTER_NOITE_EDGE` and `OUTER_NOITE_EDGE_TRUSTED_UID`. Once set, every edge dial uses the verified socket and never retries TCP. |
| `OUTER_EDGE_AUTH_SOCKET` | The decision-server Unix socket Noite's edge calls, e.g. `/run/edge-auth/edge.sock`. Paired with `OUTER_EDGE_AUTH_SECRET`; one without the other refuses to boot. |
| `OUTER_EDGE_AUTH_SECRET` | HMAC-SHA256 secret shared with Noite's edge (32-512 bytes, no whitespace). Never logged. |
| `OUTER_PUBLISH_GATE_LISTEN` | The publish-gate hook's loopback HTTP address, e.g. `127.0.0.1:8788` (loopback IP and explicit port only). Paired with `OUTER_PUBLISH_GATE_SECRET`; one without the other refuses to boot. |
| `OUTER_PUBLISH_GATE_SECRET` | HMAC-SHA256 secret shared with Noite's `NOITE_PUBLISH_GATE_SECRET` (32-512 bytes, no whitespace). Never logged. |

Setting `OUTER_HOSTED_ONLY=1`, `OUTER_NOITE_DOGFOOD`,
`OUTER_NOITE_OBJECT_ENDPOINT` or `OUTER_NOITE_CNAME_TARGET` without the grant
file refuses to boot: a half-configured Noite backend fails loudly, never
silently runs unscoped. A non-loopback `OUTER_NOITE_API` refuses too, even
with the file set. The API client and the presigned-download client both
disable redirects, so no service grant or download request follows a 3xx to
another origin.

The Noite instance must boot with `NOITE_TENANCY=cloud` and
`NOITE_INGRESS=external` (`deploy/noite.compose.yaml`).
`NOITE_TUNNEL_PUBLIC_API=grants`,
`GIT_PUBLIC_BASE=https://git.<base>` and `NOITE_DASHBOARD_ORIGINS` are
compose-owned values documented in `deploy/NOITE-CLOUD.md`. Noite's
`/ready` must report `tenancy == "cloud"` with a matching external
`edge_ingress` owner-match proof; Outer refuses a mismatched profile,
bind, uid or network namespace.

## Edge authorization socket (protected mount)

Noite's edge asks Outer, before any app bytes or wake, whether one request
may proceed. The wire is Noite's edge-auth v2 hook: `POST /v1/edge-auth` on a
Unix socket, a signed JSON body (`X-Noite-Edge-Auth: 2`, timestamp ±60 s,
`sha256=HMAC(timestamp + "." + body)`), and a signed answer
(`X-Noite-Edge-Auth-Response-Signature` over status, Location, every
Set-Cookie and the raw body). Missing socket, bad signature or timeout fails
closed. Public platform routes (`api`/`git`/`id`) are Noite's own platform
surface; this gate is for app hosts.

Outer resolves the app by `app.noite_project_id`, checks the host/surface
(tenant base or a verified custom domain for live; the flat
`<slug-prefix>-p-<hash8>` host for preview), enforces the same serving state,
PIN/password and adults-only policy, and answers `204` (allow), a bounded
challenge page/redirect with only the reserved
`__Host-outer-access`/`__Host-outer-age` cookies, or a short plain refusal.
It never returns app bytes, an app secret or a tenant header.

Create the shared directory on the host and mount it read-write into both
containers (Outer binds the socket; Noite's runner dials it):

```sh
install -d -m 0700 -o <outer-uid> -g <outer-uid> /run/edge-auth
```

```yaml
# outer compose.yaml
volumes:
  - /run/edge-auth:/run/edge-auth
```

```yaml
# Noite compose (runner)
volumes:
  - /run/edge-auth:/run/edge-auth
environment:
  NOITE_STATE_PATH_PREFIX: /.outer
  NOITE_EDGE_AUTH_SOCKET: /run/edge-auth/edge.sock
  NOITE_EDGE_AUTH_SECRET: ${NOITE_EDGE_AUTH_SECRET:?must match Outer's OUTER_EDGE_AUTH_SECRET}
  NOITE_EDGE_AUTH_CHALLENGE_PATH: /.outer/access
  NOITE_EDGE_AUTH_REPORT_PATH: /.outer/report
  NOITE_EDGE_AUTH_COOKIES: __Host-outer-access,__Host-outer-age
  # Set only when Caddy's euid differs from the parent owner (root image:
  # leave unset). Otherwise set Outer's uid.
  NOITE_EDGE_AUTH_OWNER: <outer uid>
```

The parent must be a real directory with no group/other bits, owned by root
or the connecting process; both containers must share the same uid (or set
`NOITE_EDGE_AUTH_OWNER` to Outer's uid). Outer re-checks the parent before
binding and creates the socket `0600`. Do not put the secret in a URL, a
`command:` line or an image layer: both services read it from their env file.

**Never expose this socket through the tunnel, a port publish or a network
filesystem.** It is a local authority endpoint.

**Beacon hand-back.** Upgrade Noite before Outer. Only the edge's
non-forwarding telemetry handler signs `beacon: true` for the canonical
`POST /_outer/b`. Outer requires that claim and the exact method and path
before checking the access cookie without an age cookie. A rollback to a
sender without the claim denies that POST instead of forwarding it to a
tenant with a weaker visitor policy.

**Forwarding hop guard (attested, fail closed).** The external-ingress edge
listens on loopback and trusts `X-Forwarded-For`/`CF-Connecting-IP` from that
peer set. Every tenant/build uid in the Noite container shares loopback, so
without a guard any tenant process could dial the edge directly and spoof
the visitor address. Noite installs a strict nft OUTPUT owner allowlist on
the exact edge `ip:port` (trusted uids first, then a global reject, v4 and
v6) and its `/ready` live-reads that chain, publishing
`edge_ingress{mode, bind, trusted_uid, trusted_uids, policy, netns}`.

Outer consumes that proof, not the environment:

- At boot with `OUTER_NOITE_EDGE` set it probes `{OUTER_NOITE_API}/ready`
  once and logs the outcome. A failure never takes Outer's console or
  accounts down: app routes serve 503.
- A background probe refreshes every 5 s; a proof is trusted for at most
  15 s, and **every** failed probe (transport, non-200, `ok:false`, a body
  mismatch) clears the cache before returning, so an app request never
  outlives the guard it trusts. `/ready` is never fetched per visitor.
- The match is exact: `mode=external`, `policy=owner-match`, Noite
  `tenancy=cloud`, `bind` equal to `OUTER_NOITE_EDGE`'s canonical `host:port`,
  `trusted_uids` containing `OUTER_NOITE_EDGE_TRUSTED_UID` (Outer's non-root
  euid in direct TCP, the connector uid with a socket), and `netns` equal to
  this process's own `/proc/self/ns/net` inode. The socket handshake also
  requires the connector's netns to equal Outer's, so connector, Outer and
  Noite must all be in one namespace.
- While the proof is missing, false, mismatched, unreachable or stale, app
  forwarding answers 503 and the edge decision server (when armed) denies
  every app request.
- Noite must run in the same network namespace (`network_mode: host`) with
  `NOITE_INGRESS=external` and `NOITE_EXTERNAL_INGRESS_UID` listing the
  non-root forwarder first: Outer's euid in direct TCP, or the connector uid
  with `OUTER_NOITE_EDGE_SOCKET`. Include the cloudflared uid for direct
  Tunnel traffic (`1001,999` on outer-vps).

### Root Outer: the edge connector socket

Outer's platform authority stays root (uid demotion, cgroups and nft are
root-only), but Noite's `owner-match` edge accepts only a non-root uid.
`OUTER_NOITE_EDGE_SOCKET` is the opt-in seam: `outer edge-connector` runs as
one dedicated non-root, no-capability uid, owns a Unix listener and pipes
every accepted connection to the exact `OUTER_NOITE_EDGE` loopback socket.
It reads requests never: no request byte, `Host`, DNS name or CONNECT target
can change the destination.

**Per-connection bind handshake.** Every new pooled HTTP connection starts
with a fixed, versioned frame before any HTTP byte. Outer sends its expected
loopback `SocketAddr` and its `/proc/self/ns/net` inode; the connector:

1. requires the accepted peer's kernel uid to be 0 and the request netns to
   equal its own;
2. requires the expected address to equal its own configured
   `OUTER_NOITE_EDGE` (the caller cannot make it dial anything else);
3. connects that one address under the 5 s deadline and takes the kernel
   `TcpStream::peer_addr()`;
4. replies only if that live peer equals the configured address, including
   its own netns inode.

Outer accepts the stream only when the reply is OK, the reported peer equals
its expected address, and the reported netns equals Outer's own. Hyper never
sees the connection on any mismatch, so no HTTP byte or trusted forwarding
header reaches a wrong endpoint. The same handshake runs on every fresh dial,
and the readiness probe runs it afresh too; nothing is cached. The `/ready`
proof still requires the same uid membership and namespace, and a failed
handshake clears it, keeping app routes at 503.

The proxy, the crawl and the edge client all use this one centralized edge
client. In direct TCP mode it dials the configured loopback origin; with a
socket it uses only the verified connector. There is no separate reqwest
Unix path, no safe-mode TCP fallback after a socket error, and no
caller-chosen authority. Ordinary bodies, half-close and WebSocket upgrades
are preserved by the relay and by the shared client.

**Sockets are never replaced blindly.** Startup takes an exclusive `flock`
on a sibling `.lock` file (0600, O_NOFOLLOW) held for the listener lifetime.
Under that lock, an existing self-owned socket is live-probed with a 250 ms
connect: success or timeout refuses startup, only `ECONNREFUSED`/`ENOENT`
allows stale cleanup, the inode is compared again immediately before unlink,
and the new socket is bound at a short temporary path, chmodded 0600, and
published with `RENAME_NOREPLACE`. No process-wide umask is changed after
workers start, and a live server is never unlinked, replaced or moved.

**Overload is fail-fast.** At most 512 relays are in flight. A connection
accepted at the cap is closed immediately instead of blocking the accept
loop; the proxy sees a transport error (502) and existing streams keep
flowing.

Provision as the connector uid (the parent must be 0700 and owned by it; the
connector creates it if missing, and refuses a link, a foreign owner or any
group/other bit on the parent or socket):

```sh
install -d -m 0700 -o <connector-uid> -g <connector-gid> /run/outer-edge
env -i PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
  OUTER_NOITE_EDGE=http://127.0.0.1:8091 \
  OUTER_NOITE_EDGE_SOCKET=/run/outer-edge/edge.sock \
  OUTER_NOITE_EDGE_TRUSTED_UID=<connector-uid> \
  /usr/bin/setpriv --reuid <connector-uid> --regid <connector-gid> --clear-groups \
  --no-new-privs --bounding-set=-all --inh-caps=-all --ambient-caps=-all \
  /usr/local/bin/outer edge-connector
```

The connector is a dedicated non-login UID with no capabilities, no
`NoNewPrivileges` exemption, no app secrets and no inherited environment
beyond the three `OUTER_NOITE_EDGE*` values. Mount the runtime directory
only into root Outer and the connector. Do not mount it into Noite, tenant
containers or any other service: Noite reaches the edge over its own loopback
TCP port and never needs this socket. Set the same three variables in root
Outer's env. On every new pooled dial Outer re-checks the path (not a link, a
socket, owned by the connector uid, mode 0600, private parent), then
`SO_PEERCRED` and the handshake netns/peer checks above; a stale stat or an
earlier probe never waives them. The connector symmetrically requires kernel
uid 0, so only root Outer can use it. No privileged helper, capability or
credential mount is added.

**Policy gate.** The edge decision server calls
`platform::policy::authorize_host`. It requires a ready `app_hosted_policy`
generation, a matching `applied_index` (so a local `noindex` denies until
Noite's route agrees), a live serving decision, and a host positively owned
at that generation: tenant base, canonical flat
`<slug-prefix>-p-<hash8>` preview, legacy two-level
`<label>.<slug>.<base>` preview, or an `app_hosted_domain` row for a custom
host with a current Pro owner. Missing tables/row, a pending transition or
any database error denies. Apply the policy migration before restarting
Outer; a missing table denies every app decision.

## Publish gate (moderation before activation)

Noite consults the publish gate synchronously after a build and before it
stages or activates anything, as the instance-configured hook from stack
spec §4.6. With `OUTER_PUBLISH_GATE_LISTEN` + `OUTER_PUBLISH_GATE_SECRET`
set in Outer and `NOITE_PUBLISH_GATE_URL=http://<listen>/v1/publish-gate`
plus the same `NOITE_PUBLISH_GATE_SECRET` in Noite, every Noite app deploy
carries its `{deploy_id, project_id, slug, sha, target, files, text}`
manifest to Outer first.

Outer answers from the local database, never from a client header:

- **Signature**: `X-Noite-Gate-Timestamp` (RFC 3339, ±60 s) and
  `X-Noite-Gate-Signature: sha256=HMAC(timestamp + "." + body)`. Unsigned,
  stale, replayed or malformed requests get a `503` with no decision, and
  Noite's `NOITE_PUBLISH_GATE_ON_ERROR=deny` fails the deploy.
- **Identity**: the signed `project_id` must resolve to that exact app row
  (`platform='noite'`, matching `noite_project_id` and `slug`), and the
  app's `app_hosted_policy` generation must equal its ready generation. An
  unknown project, a row without a Noite project, a stale slug or an
  in-flight reconcile is a generic `deny`.
- **Decision**: Outer checks the file inventory, sizes and hashes before
  extracting reviewable text. Jev reviews it along with the app slug and
  name. A content denial records a `moderation_check` (stage `gate`,
  deploy ID and SHA). A failed check leaves the previous version serving.
- **Never emitted yet**: the wire also defines `hold`; Outer's moderation
  predicates only block activation (`deny`) or let it proceed (`allow`), so
  a held or suspended app keeps its state.

The inventory is limited to 3,000 files, excluding vendored and VCS trees.
Reviewable files must be valid text, at most 1 MiB each and 8 MiB together;
the signed JSON request must fit 16 MiB. The gate covers the build output,
not content written by visitors. The hook is disabled when Noite has no gate
URL; a pointed-at missing listener fails deploys closed. Keep the listener
on loopback, outside the public router, and use a separate key from edge
authorization.

**Enable order.** Configure AI Gateway, `OUTER_CRAWL_HOSTED=1`,
`OUTER_PUBLISH_GATE_LISTEN=127.0.0.1:8788` and `OUTER_PUBLISH_GATE_SECRET`
in Outer. Verify the listener is available and the edge ingress proof is
fresh. Then set `NOITE_PUBLISH_GATE_URL` and `NOITE_PUBLISH_GATE_SECRET`
in `noite.env` and recreate the Noite service. The compose pins
`NOITE_PUBLISH_GATE_ON_ERROR=deny` and `NOITE_PUBLISH_GATE_TIMEOUT_SECS=120`
(the 10 s default fail-closes chunky apps; a 14k-chunk app measured ~13 s
for gate classification). Verify a clean deploy and a denied deploy on a
disposable project; the latter must leave the clean version live. To
disable, clear the Noite pair and recreate Noite before removing the Outer
listener.

## Settings, domains and lifecycle

App settings go through the same Outer MCP tools and console cards, backed
by Noite:

- **Secrets/env** (`set_secret`, console secrets, `open_app` include):
  `GET .../env` lists names with values masked; `POST .../env` with
  `secret: true` sets one (sealed by Noite, write-only on read);
  `DELETE .../env/{name}` removes one and carries no body. Reads mint
  `project:read`; writes mint `project:deploy`. Outer still enforces its
  name policy, reserved names, 4 KiB cap and 50-secret cap before calling;
  Noite never receives a value it would echo back.
- **Custom domains** (`set_domain`, console Custom domain card): claim,
  verify and remove via `.../domains` with the instance grant
  (`instance:domains` is not mintable). Pro and one-per-app stay Outer
  rules. A claim is `pending` with `_noite-challenge.<host>` TXT ownership;
  `verified` maps to the card's `active`. Console Refresh and a repeated
  `set_domain` re-run verification, surfacing Noite's DNS hint. The manager
  domain listing also returns the pending token plus server DNS hints
  (`challengeName`, and `cnameTarget` when `NOITE_CF_FALLBACK_HOST` is
  configured), which Outer prefers over its derived/local values. That
  listing only ever serves owner-gated callers (console `owner_app`, MCP
  `set_domain` and the `open_app` domain include) and the internal policy
  reconcile, which never renders tokens — a collaborator never receives the
  manager token.
- **Visibility / keep-warm** (`configure_app`): `unlisted` maps to
  `indexPolicy: noindex`, `public` to `index`; keep-warm on is
  `sleepAfterS: 0`, off is Free 15 min / the Noite platform default on Pro.
  The visitor gate and adults-only flag stay Outer product state (they are
  enforced by the forwarding gate, not by Noite).
- **Initial setup**: provisioning creates the project, labels it, then
  reconciles the plan-owned limits (request cap, log retention, backups,
  idle timeout, indexing) with a read-then-write, so retries and a newer
  Noite create that already carries the policy do not write twice.
- **State**: `PUT .../state` (`active|sleeping|held|suspended|expired`) uses
  the instance grant; `GET .../state` is a project read and mints
  `project:read`. The pair is available to lifecycle work; config tools do
  not flip state on their own.

Every mutation sends a stable `Idempotency-Key` header (action + project +
body) because the `/api/v1` mutation bodies cannot all carry one yet. Do not
auto-retry a timed-out write: these routes are replay-safe by construction
(env upsert by name, re-claimed domain, full-replacement limits), but a lost
response is reported, not retried blindly.

A durable per-app policy generation (`app_hosted_policy`,
`app_hosted_domain`, `noite_usage_cursor`, `app_usage_window`) is advanced in
the same SQLite transaction as every local policy input: plan downgrade,
ownership transfer, ban/suspend/restore, crawl hold/suspend/lift, expiry and
custom-domain add/verify/remove. The reconcile sweep applies, in order,
`outer.owner`/`outer.app`/`outer.move` labels, the effective serving state,
plan limits and `indexPolicy`, pending custom-domain removals, and finally
`ready_generation = generation` and `applied_index` via CAS. A non-ready
generation or applied-index mismatch denies at the edge. Downgrade and
transfer remove custom-domain claims and set public apps to `noindex`;
moderation/expiry/stop map to Noite's `suspended`/`held`/`expired` states;
a global custom-host check requires a current Pro owner.

## Data, builds and metering

- **Archives** (`POST /api/v1/projects/{id}/archives`) mint `project:read`;
  Noite accepts `project:read` for source archives.
- **Reads**: history and compare summaries carry the full commit message
  (`subject + "\n\n" + body`); tree reads request `lines=true` for per-file
  line counts; diffs request `mode=two-dot` for the literal `base..head`
  comparison. An empty repo answers `(no commits)` for history and 404
  `not_found` for tree/file reads. `check` uses the non-serving build
  operation (`POST …/builds`, `GET …/builds/{id}`); a pinned image without
  the route maps to typed `unsupported` and never falls back to publishing a
  preview.
- **Writes/deploys**: `stage` stores cumulative ops locally from the recorded
  main base and sends only the current call's ops against the draft ref;
  `ship` lands one `main` commit whose tree is the draft's tree and whose
  message is the ship message, then joins the production attempt for that
  sha (exactly one deploy). CAS failures map to coded `tip_moved` /
  `blob_conflict` 409s; Noite's response policy genericizes plain-text 4xx
  reasons, so callers decide from status plus attempts they already read.
  `deploy_status` scopes to production vs preview attempts; `rollback_to`
  matches a sha prefix over production attempts and accepts `success` or
  `superseded` attempts. Idempotency keys are derived from the request
  (never random), so client retries replay instead of creating a second
  commit/deploy.
- **Data**: Console data panels and `db_query`, `list_backups`,
  `backup_database`, `restore_backup` run against Noite D1/R2/DO under
  scoped `project:data:read`/`project:data:write` grants. Outer's plan guards
  (including frozen-storage write refusal) run first.
- **Storage and request caps**: the hourly sweep (`check_storage`,
  `crates/outer/src/limits.rs`) reads the usage feed `d1_bytes` and `r2_bytes`
  gauges (freshness bound 2 h; never summed across windows or apps).
  `durable_bytes` is engine/DO bytes and is never read as D1. A fresh sample
  over its plan cap freezes storage; a freeze clears only when both fresh
  gauges are at or under cap; missing/stale gauges preserve the decision.
  Console R2 upload additionally refuses prospectively under the per-app
  mutation lock when an authoritative listing plus net new bytes would pass
  the cap. Request caps stay soft Outer-side: `plan_limits` sends
  `monthlyCap: 0` (uncapped) and the hourly `check_requests_caps` adds the
  feed's monthly `requests` totals to the soft-cap email path.
- **Usage feed and build minutes**: the feed is consumed hourly and every
  5 minutes (`FEED_TICK_INTERVAL`). `feedVersion: 3` includes optional
  `builderMs`; admission charges measured builder time when present and
  falls back to the wall-clock `value` when absent, summed with legacy
  records against the plan's daily cap. The day is the record's event-time
  window day, not the sweep day; owner attribution stays application-time.
  `noite_project_owner` rows are kept after app deletion for late records
  under the 35-day retention horizon.

## Instance compose sync and Cloudflare

`deploy/noite.compose.yaml` is the source of truth for the co-located cloud
Noite instance; `deploy/release.sh` releases Outer only and never syncs Noite.
The host copy at `/srv/outer-noite/noite.compose.yaml` is installed by hand
and synced atomically with:

```sh
deploy/sync-noite-instance.sh <ssh-target>
```

After any pin/env change, run that sync (or `install -m 0644`) and follow the
host checks in `deploy/NOITE-CLOUD.md`; otherwise the host copy silently
keeps running the old pin/env. See `deploy/NOITE-CLOUD.md` for the full cloud
stack runbook, public platform host checks, canary and rollback.

Custom-domain Cloudflare registration is Noite-side and optional. Configure
in `/srv/outer-noite/noite.env` (see `deploy/noite.env.example`), then
recreate Noite:

- `NOITE_CF_API_TOKEN` + `NOITE_CF_ZONE_ID` — set together or not at all
  (Noite refuses to boot with only one). The token is scoped to ONE zone with
  exactly two permissions: Zone → Custom Hostnames → Edit and Zone → Cache
  Purge → Edit. No DNS Edit (the owner publishes CNAME/TXT at their own
  provider), no Account permissions, no global API key. Capabilities used:
  create/poll/delete `custom_hostnames` on the zone, and `purge_cache` by
  hostname on state changes (best-effort, warn-only).
- `NOITE_CF_FALLBACK_HOST` — the fallback-origin hostname custom hostnames
  CNAME to (a bare DNS hostname; Noite refuses a malformed set value).
  Prerequisites on the zone: Cloudflare for SaaS is configured with that
  fallback origin, and its DNS record exists pointing at the host's loopback
  edge. Noite serves it as `cnameTarget` on domain rows; keep
  `OUTER_NOITE_CNAME_TARGET` set as the fallback for rows without one.

**Instance master-key backup.** Sealed env secrets are encrypted under the
instance master key the runner generates at `<data dir>/master.key`
(`noite-data` volume, mode `0600`) unless `NOITE_MASTER_KEY` is set. Do not
set it in the compose env: back the generated file up *with* the volume
(encrypted, offline). Losing or replacing it after secrets are sealed strands
every sealed row — Noite fails closed (`MissingKey`/`KeyChanged`) rather
than silently generating a fresh key. Restores must bring the SQLite DB and
`master.key` back together.

## Bootstrap the service grant (on the Noite host)

The bearer is a service-principal instance grant with exactly the 7 closed
scopes — never `instance:admin`, never `project:sandbox`:

```sh
principal_json=$(noite-runner admin principal create --kind service --display "outer-prod")
principal_id=$(printf '%s\n' "$principal_json" | sed -n 's/.*"principal_id": "\([^"]*\)".*/\1/p')
grant_json=$(noite-runner admin grant create \
  --principal "$principal_id" \
  --scope instance:projects --scope instance:limits --scope instance:state \
  --scope instance:domains --scope instance:usage --scope instance:grants \
  --scope instance:audit \
  --instance --ttl-secs 31536000 --label outer-prod)
bearer=$(printf '%s\n' "$grant_json" | sed -n 's/.*"bearer": "\([^"]*\)".*/\1/p')
if [ -z "$bearer" ]; then
  echo "error: grant create printed no bearer" >&2
  exit 1
fi
umask 077
printf '%s' "$bearer" > /srv/outer/tls/noite-grant
chmod 600 /srv/outer/tls/noite-grant
```

Provisioning uses the service grant because at create time there is no
project yet to scope anything to: the first call names only labels
(`outer.owner`), and everything after it uses per-action project grants
minted from this one. Per user action Outer mints a short-lived project
grant (`POST /api/v1/grants`, TTL at most 900 s, cached until the real
remaining expiry per project/scope-set/label) and uses it for that action's
calls only. Concurrent actions on one key share a single wire mint; other
keys never wait on it. Mint and use are audited on the Noite side.

Rotate by minting a new grant (new `--label`, e.g. `outer-prod-2`),
extracting its bearer to a temp file in the same directory, `chmod 600`,
atomically renaming it over the grant file, and restarting Outer; then
revoke the old grant (`noite-runner admin grant revoke --id <id>`).
The Noite console at `https://app.noite.now` shows the `outer` service
principal and its managed projects; the instance admin can inspect them
there without receiving Outer user credentials.

## Operate

- **Project identity** on Noite is labels: `outer.owner=<outer user id>` and
  `outer.app=<outer app id>`, resolved via `GET /api/v1/projects?label=…`;
  `outer.move` marks an in-flight move.
- **Deletes stay complete**: app delete, billing and inactivity sweeps, and
  failed seeds all delete the Noite project best-effort (warn, never fail;
  404 counts as done). A failed create's compensation deletes the project
  and leaves local state consistent.
- **Platform dispatch**: rows without a Noite project id are refused by
  platform dispatch; production has no local execution path. Legacy
  `OUTER_NOITE_DOGFOOD`/`OUTER_HOSTED_ONLY` gates only affect default
  creation, not the fact that all apps run on Noite.

## Contract fixtures and canary

CI runs the real contracts against pinned cloud Noite images:

- `noite-contract` (`e2e/noite-contract.compose.yml`,
  `crates/outer/tests/noite_contract.rs`): project lifecycle, labels,
  idempotency, grant cache/refusals (`project:sandbox` remains a 400 scope
  ceiling), commits/drafts/builds/deploys, settings, domains and data.
- `noite-edge-contract` / `noite-app-contract`
  (`e2e/noite-edge-fixture.sh`, `e2e/noite-edge.compose.yml`,
  `crates/outer/tests/noite_edge_contract.rs`): real-wire edge-auth,
  connector transport and app delivery on the production profile
  (`NOITE_TENANCY=cloud`, `NOITE_INGRESS=external`).
- `noite-publish-gate-contract` (`e2e/noite-publish-gate-fixture.sh`,
  `e2e/noite-publish-gate.compose.yml`,
  `crates/outer/tests/noite_publish_gate_contract.rs`): real Noite → Outer
  publish gate.
- `e2e/noite-cloud-canary.sh` (workflow `.github/workflows/noite-cloud-canary.yml`)
  is the independent non-gating boot proof for `deploy/noite.compose.yaml`:
  cloud `/ready`, public platform host routing, one disposable project,
  loopback fleet binds, scoped-key round trip, and full cleanup.

A change to the Noite wire contract adds or extends the matching
`#[ignore]`d probe under `crates/outer/tests/noite_*.rs` plus its fixture
before changing the adapter. Never float the Noite image: bump
`deploy/noite.pin` and every compose/CI occurrence together and run
`scripts/check-pins.sh`.

## Troubleshoot

- Outer refuses to boot with the Noite env set: the grant file is missing,
  unreadable, empty, or holding JSON instead of the bare bearer. Check the
  path and mode (`0600`, owned by `outer`).
- `noite refused (…)` in logs: the message comes from Noite's
  `{code, message}` body. 401/403 on every call usually means the service
  grant was revoked or lost a scope — re-mint with all 7 scopes. 429 past
  60 mints a minute per principal means the grant cache is bypassed
  somewhere; report it, don't raise the limiter.
- App routes answer 503 while the console works: the edge ingress proof is
  missing/stale or no longer `tenancy=cloud` owner-match. Check
  `OUTER_NOITE_EDGE`, the configured trusted uid and `/ready` on loopback.
- Public `api.<base>`/`git.<base>` answer the old 404 guard: the instance is
  not on the cloud profile or `NOITE_TUNNEL_PUBLIC_API` is not `grants`.
- Contract drift (new Noite pin behaves differently): the fail-before probes
  in `crates/outer/tests/noite_contract.rs` codify the `/api/v1` wire contract
  (label filter, idempotency key, project delete, re-create after delete,
  grant mint cache, scope refusals). Run them against the candidate Noite
  before re-pinning.
