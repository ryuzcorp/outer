# Hosted Noite backend (stack spec §7 phase 3)

The native fleet/git/store backend was deleted (stack spec §6): apps are
created and served only through the hosted Noite backend
(`platform='noite'`) over the loopback `/api/v1` API, and platform dispatch
refuses any legacy `native` row. `OUTER_NOITE_GRANT_FILE` configures that
backend; `OUTER_NOITE_DOGFOOD` selects which accounts' new apps are
created hosted, and `OUTER_HOSTED_ONLY=1` forces every new app onto
Noite. The phase-by-phase notes below record how the hosted path was
built and activated.
 
## Configure

`deploy/outer.env.example` documents the knobs; they live in
`/srv/outer/outer.env` on prod when the hosted backend is enabled:

| Variable | Meaning |
|---|---|
| `OUTER_NOITE_API` | Hosted Noite `/api/v1` base (default `http://127.0.0.1:8080`). Loopback only (`127.0.0.1`, `::1`, `localhost`): anything else refuses to boot, so the service grant never travels to a remote host. |
| `OUTER_NOITE_GRANT_FILE` | File holding only the service-grant bearer (unset: no hosted Noite client configured). Prod: `/tls/noite-grant` in the container, i.e. `/srv/outer/tls/noite-grant` on the host (the existing read-only `:ro` mount). |
| `OUTER_NOITE_DOGFOOD` | Accounts whose new apps are created on Noite (comma-separated account ids, or `*` for every account; default empty: no hosted apps). With `*`, `outer app create` refuses every account (use MCP/console, which seed the hosted repo and join the production deploy). Do not flip `*` before the hosted activation blockers below clear: storage caps and billing metering are not authoritative yet, so it is a rollout decision, not just a matcher change. |
| `OUTER_HOSTED_ONLY` | Hosted-only creation gate (Outer-side, set in `outer.env`; default unset/off): `1` forces every new app onto Noite regardless of `OUTER_NOITE_DOGFOOD`. Boot refuses without `OUTER_NOITE_GRANT_FILE`. While on, `outer app create` refuses every account — use MCP/console, which seed the hosted repo and join the production deploy. |
| `OUTER_NOITE_OBJECT_ENDPOINT` | Origin (scheme, host and port) of the presigned snapshot downloads Noite returns: set it to Noite's `S3_PUBLIC_ENDPOINT`. Outer refuses a download URL from any other origin and refuses downloads entirely while unset (listing, creating and restoring snapshots still work). |
| `OUTER_NOITE_CNAME_TARGET` | Fallback CNAME target for pending custom domains (e.g. `domains.noite.now`). A 3493685 domain row's server-provided `cnameTarget` (from `NOITE_CF_FALLBACK_HOST`) wins when present; this value covers older pins (e.g. a beta.3 rollback) and rows without one. |
| `OUTER_NOITE_EDGE` | Noite's loopback edge origin for phase-3 forwarding, e.g. `http://127.0.0.1:8091`. Keep it on loopback with an explicit port. Unset fails a hosted app closed. |
| `OUTER_NOITE_EDGE_TRUSTED_UID` | Required with `OUTER_NOITE_EDGE`: the only uid the shared deployment guard admits to the loopback edge. Non-root and dedicated to the connector; a tenant/build uid must never reach the edge, or trusted `CF-Connecting-IP`/`X-Forwarded-For` attestation is spoofable. Direct TCP also requires it to equal Outer's euid; with `OUTER_NOITE_EDGE_SOCKET` it is the connector uid instead. |
| `OUTER_NOITE_EDGE_SOCKET` | Optional root-Outer transport: the dedicated non-root connector's Unix socket (absolute, mode 0600 in a 0700 parent the connector owns). Requires `OUTER_NOITE_EDGE` and `OUTER_NOITE_EDGE_TRUSTED_UID` (the connector uid). Once set, every edge dial uses the verified socket and never retries TCP. |
| `OUTER_EDGE_AUTH_SOCKET` | The decision-server Unix socket Noite's edge calls, e.g. `/run/edge-auth/edge.sock`. Paired with `OUTER_EDGE_AUTH_SECRET`; one without the other refuses to boot. |
| `OUTER_EDGE_AUTH_SECRET` | HMAC-SHA256 secret shared with Noite's edge (32-512 bytes, no whitespace). Never logged. |
| `OUTER_PUBLISH_GATE_LISTEN` | The publish-gate hook's loopback HTTP address, e.g. `127.0.0.1:8788` (loopback IP and explicit port only). Paired with `OUTER_PUBLISH_GATE_SECRET`; one without the other refuses to boot. |
| `OUTER_PUBLISH_GATE_SECRET` | HMAC-SHA256 secret shared with Noite's `NOITE_PUBLISH_GATE_SECRET` (32-512 bytes, no whitespace). Never logged. |

Setting `OUTER_HOSTED_ONLY=1`, `OUTER_NOITE_API`, `OUTER_NOITE_DOGFOOD`,
`OUTER_NOITE_OBJECT_ENDPOINT` or `OUTER_NOITE_CNAME_TARGET` without the
grant file refuses to boot: a half-configured Noite backend must fail
loudly, never silently run unscoped. A non-loopback `OUTER_NOITE_API`
refuses too, even with the file set. The API client and the
presigned-download client both disable redirects, so no service grant or
download request follows a 3xx to another origin.

## Edge authorization socket (protected mount)

Noite's edge asks Outer, before any app bytes or wake, whether one request
may proceed. The wire is Noite's pinned v2 hook: `POST /v1/edge-auth` on a
Unix socket, a signed JSON body (`X-Noite-Edge-Auth: 2`, timestamp ±60 s,
`sha256=HMAC(timestamp + "." + body)`), and a signed answer
(`X-Noite-Edge-Auth-Response-Signature` over status, Location, every
Set-Cookie and the raw body). There is no TCP form, no redirect following
and no proxy: a missing socket, bad signature or timeout fails closed.

Outer resolves the app by `app.noite_project_id`, checks the host/surface
(tenant base or a verified custom domain for live; the flat
`<slug-prefix>-p-<hash8>` host for preview), enforces the same serving
state, PIN/password and adults-only policy as its native proxy, and answers
`204` (allow), a bounded challenge page/redirect with only the reserved
`__Host-outer-access`/`__Host-outer-age` cookies, or a short plain refusal.
It never returns app bytes, an app secret or a tenant header.

Create the shared directory on the host and mount it read-write into both
containers (Outer binds the socket; Noite's runner dials it):

```sh
# The native-only image may run as root. Noite refuses a root
# NOITE_EXTERNAL_INGRESS_UID, so the phase-3 edge hop needs a non-root uid:
# either run Outer itself as one dedicated non-root uid, or keep Outer root
# and use OUTER_NOITE_EDGE_SOCKET (see "Root Outer" below). Either way own
# the 0700 parent with the connecting uid (validate_socket_parent accepts
# root or the process euid only; Noite's 0700 mount check accepts the named
# owner).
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
  # Required: the challenge path must sit under the state prefix.
  NOITE_STATE_PATH_PREFIX: /.outer
  NOITE_EDGE_AUTH_SOCKET: /run/edge-auth/edge.sock
  NOITE_EDGE_AUTH_SECRET: ${NOITE_EDGE_AUTH_SECRET:?must match Outer's OUTER_EDGE_AUTH_SECRET}
  NOITE_EDGE_AUTH_CHALLENGE_PATH: /.outer/access
  NOITE_EDGE_AUTH_REPORT_PATH: /.outer/report
  NOITE_EDGE_AUTH_COOKIES: __Host-outer-access,__Host-outer-age
  # Only when Caddy's euid differs from the parent owner (root-run image:
  # leave it unset). Otherwise set Outer's uid.
  NOITE_EDGE_AUTH_OWNER: <outer uid>
```

The parent must be a real directory with no group/other bits, owned by root
or the connecting process; both containers must share the same uid (or set
`NOITE_EDGE_AUTH_OWNER` to Outer's uid). Outer re-checks the parent before
binding and creates the socket `0600`. Do not put the secret in a URL, a
`command:` line or an image layer: both services read it from their env
file.

**Never expose this socket through the tunnel, a port publish or a
network filesystem.** It is a local authority endpoint.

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
  once and logs the outcome. A failure never takes native apps or the
  console down: noite routes simply serve 503.
- A background probe refreshes every 5 s; a proof is trusted for at most
  15 s, and **every** failed probe (transport, non-200, `ok:false`, a body
  mismatch) clears the cache before returning, so a hosted request never
  outlives the guard it trusts. `/ready` is never fetched per visitor.
- The match is exact: `mode=external`, `policy=owner-match`, Noite
  `tenancy=hosted`, `bind` equal to `OUTER_NOITE_EDGE`'s canonical
  `host:port`, `trusted_uids` containing `OUTER_NOITE_EDGE_TRUSTED_UID` (Outer's
  non-root euid in direct TCP, the connector uid with a socket), and
  `netns` equal to this process's own `/proc/self/ns/net` inode. The socket
  handshake also requires the connector's netns to equal Outer's, so the
  connector, Outer and Noite must all be in one namespace. A different
  namespace cannot be reached over one loopback hop, so a mismatch means it
  is not the same host stack.
- While the proof is missing, false, mismatched, unreachable or stale, the
  phase-3 forward answers 503 and the edge decision server (when armed)
  denies every request. Native apps never consult this state.
- The two containers must share the network namespace
  (`network_mode: host`) and Noite must run with `NOITE_INGRESS=external`
  and `NOITE_EXTERNAL_INGRESS_UID` listing the non-root forwarder first:
  Outer's euid in direct TCP, or the connector uid with
  `OUTER_NOITE_EDGE_SOCKET`. Include the cloudflared uid for direct Tunnel
  traffic (`1001,999` on outer-vps).

Activation still needs the external gate below; readiness proves the hop,
not edge caching or the public CDN.

### Root Outer: the edge connector socket

The native platform authority must stay root (uid demotion, cgroups and nft
are root-only), but Noite's `owner-match` edge accepts only a non-root uid.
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
header reaches a wrong endpoint. The same handshake runs on every fresh
dial, and the readiness probe runs it afresh too; nothing is cached. The
`/ready` proof still requires the same uid membership and namespace, and a
failed handshake clears it, keeping hosted routes at 503.

The proxy, the hosted crawl and the move route probe all use this one
centralized edge client. In direct TCP mode it dials the configured loopback
origin; with a socket it uses only the verified connector. There is no
separate reqwest Unix path, no safe-mode TCP fallback after a socket error,
and no caller-chosen authority. Ordinary bodies, half-close and WebSocket
upgrades are preserved by the relay and by the shared client.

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
flowing. Fair admission/queueing per tenant is a separate policy; this
connector only prevents a global stall.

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
beyond the three `OUTER_NOITE_EDGE*` values. A systemd unit equivalent:

```ini
[Service]
User=<connector-uid>
Group=<connector-gid>
RuntimeDirectory=outer-edge
RuntimeDirectoryMode=0700
Environment=OUTER_NOITE_EDGE=http://127.0.0.1:8091
Environment=OUTER_NOITE_EDGE_SOCKET=/run/outer-edge/edge.sock
Environment=OUTER_NOITE_EDGE_TRUSTED_UID=<connector-uid>
ExecStart=/usr/local/bin/outer edge-connector
NoNewPrivileges=yes
CapabilityBoundingSet=
AmbientCapabilities=
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
PrivateTmp=yes
ProtectSystem=strict
ReadWritePaths=/run/outer-edge
```

The connector must share Outer's network namespace: on a host-network Outer
that is automatic; with a container/private-netns Outer add
`JoinsNamespaceOf=outer.service` (or `NetworkNamespacePath=/proc/<outer-pid>/ns/net`),
otherwise the fixed loopback upstream is unreachable and hosted routes fail
closed.

Mount the runtime directory only into root Outer and the connector. Do not
mount it into Noite, tenant containers or any other service: Noite reaches
the edge over its own loopback TCP port and never needs this socket. Set the
same three variables in root Outer's env. On every new pooled dial Outer
re-checks the path (not a link, a socket, owned by the connector uid, mode
0600, private parent), then `SO_PEERCRED` and the handshake netns/peer checks
above; a stale stat or an earlier probe never waives them. The connector
symmetrically requires kernel uid 0, so only root Outer can use it. No
privileged helper, capability or credential mount is added.

With the variable unset, the direct euid-attested TCP mode described above is
unchanged; no native path consults either mode. Do not enable this on
production until the activation gate below passes.

**Policy gate.** The edge decision server now calls
`platform::policy::authorize_host` (the interim table-reading predicate is
gone). It requires a ready `app_hosted_policy` generation, a matching
`applied_index` (so a local `noindex` denies until Noite's route agrees), a
live serving decision, and a host positively owned at that generation:
tenant base, canonical flat `<slug-prefix>-p-<hash8>` preview, legacy
two-level `<label>.<slug>.<base>` preview, or an `app_hosted_domain` row for
a custom host with a current Pro owner. Missing tables/row, a pending
transition or any DB error denies. Apply the policy migration before
restarting Outer; a missing table denies every decision. This swap is what
arms edge attestation; the activation gate below stays closed until it is
proven.

## Publish gate (moderation before activation)

Noite consults the publish gate synchronously after a build and before it
stages or activates anything, as the instance-configured hook from stack
spec §4.6. With `OUTER_PUBLISH_GATE_LISTEN` + `OUTER_PUBLISH_GATE_SECRET`
set in Outer and `NOITE_PUBLISH_GATE_URL=http://<listen>/v1/publish-gate`
plus the same `NOITE_PUBLISH_GATE_SECRET` in Noite, every hosted deploy
carries its `{deploy_id, project_id, slug, sha, target, files, text}`
manifest to Outer first.

Outer answers from the local database, never from a client header:

- **Signature**: `X-Noite-Gate-Timestamp` (RFC 3339, ±60 s) and
  `X-Noite-Gate-Signature: sha256=HMAC(timestamp + "." + body)`. Unsigned,
  stale, replayed or malformed requests get a `503` with no decision, and
  Noite's default `NOITE_PUBLISH_GATE_ON_ERROR=deny` fails the deploy.
- **Identity**: the signed `project_id` must resolve to that exact hosted
  row (`platform='noite'`, matching `noite_project_id` and `slug`), and the
  app's `app_hosted_policy` generation must equal its ready generation. An
  unknown project, a native row, a stale slug or an in-flight reconcile is
  a generic `deny`.
- **Decision**: Outer checks the file inventory, sizes and hashes before
  extracting reviewable text. Jev reviews it along with the app slug and
  name. A content denial records a `moderation_check` (stage `gate`,
  deploy ID and SHA). A failed check leaves the previous version serving.
- **Never emitted yet**: the wire also defines `hold`; Outer's moderation
  predicates only block activation (`deny`) or let it proceed (`allow`), so
  a held or suspended app keeps its state.

**Use a hosted runner with complete manifests.** The earlier sampled
runner is incompatible. The inventory is limited to 3,000 files, excluding
vendored and VCS trees. Reviewable files must be valid text, at most
1 MiB each and 8 MiB together; the signed JSON request must fit 16 MiB.
Exceeding a limit stops the deploy rather than sending a partial review.
The gate covers the build output, not content written by visitors.

The hook is disabled when Noite has no gate URL. If Noite points at a
missing listener, deploys fail closed. Keep the listener on loopback,
outside the public router, and use a separate key from edge authorization.

**Enable order.** Configure AI Gateway, `OUTER_CRAWL_HOSTED=1`,
`OUTER_PUBLISH_GATE_LISTEN=127.0.0.1:8788` and `OUTER_PUBLISH_GATE_SECRET`
in Outer. Verify the listener is available and the edge ingress proof is
fresh. Then set `NOITE_PUBLISH_GATE_URL` and `NOITE_PUBLISH_GATE_SECRET`
in `noite.env` and recreate the Noite service. Hosted compose pins
`NOITE_PUBLISH_GATE_ON_ERROR=deny` and `NOITE_PUBLISH_GATE_TIMEOUT_SECS=120`
(the 10s default fail-closes chunky apps; a 14k-chunk app measured ~13s
for gate classification). Verify a clean deploy and a denied
deploy on a disposable project; the latter must leave the clean version
live. To disable, clear the Noite pair and recreate Noite before removing
the Outer listener.

## Hosted errors

Before deploying this client, upgrade the hosted runner to a build with
`PATCH /api/v1/projects/{id}/errors`. Console and MCP send the selection as one
operation with a project-scoped `project:deploy` grant. This updates only
production issues. Failed calls never write to Outer's historical issue
table. If the response is lost, check issue status before retrying.

The same runner must support `status=all`, `source=server`, trailing-hour
5xx counts and timestamped hourly series on project error reads. Console and
MCP read production issues under `project:read`; a missing hosted backend is
an error, never a request to read stale local history. The trailing-hour
counter fills from upgrade onward. The detail panel shows the latest
occurrence's trace and frames, using its event time for the whole trace.

## Hosted after-live crawl

`OUTER_CRAWL_HOSTED=1` also puts hosted apps into the periodic after-live
crawl and the report-triggered crawl. Their `/` plus same-origin links are
fetched through `OUTER_NOITE_EDGE` with the app's public Host and the
trusted loopback forwarding headers, and only while the shared external
ingress proof (`EdgeIngress::is_ready`, the same live handle the proxy
forwards with) is fresh. A missing, unproven or stale proof refuses that
app's crawl: it is never fetched on configuration alone, and never falls
back to a native loopback port. Pages go through the same extraction, Jev
predicates and `moderation_check` rows as native. A hold or suspension
writes the local `moderation_state` and bumps the `app_hosted_policy`
generation, so the existing reconcile applies the effective Noite state;
fleet stops and Cloudflare purges are skipped for hosted rows. Default 0:
the edge request can wake a sleeping project. A PIN/password or adults-only
gate answers the crawl with its own challenge page; the challenge is not app
content, so the crawl records no evidence from it and reviews only ungated
pages (native reads the fleet directly and is not gated). A Noite state page
or an edge-auth refusal is never read as clean evidence: no pass check, lift
or email is produced from it. A hosted hold is admin-only — a crawl or
`request_review` cannot lift it until a Noite look-token/internal content
read exists. With hosted crawling enabled, the MCP deploy follow-up,
periodic sweep and abuse reports can all trigger checks of the live app.

## Real-wire fixture

`e2e/noite-edge.compose.yml` + `e2e/noite-edge-fixture.sh` +
`crates/outer/tests/noite_edge_contract.rs` run the real wire end to end:
the real Noite image (real Caddy `edge_routes` module, hosted tenancy and
external ingress with the live nft allowlist), the real protected Unix
socket, and Outer's real decision server bound by the test. Nothing is
fake — not Caddy, not the HMAC, not the socket, not `/ready`.

The fixture runs the production profile (`NOITE_TENANCY=hosted`,
`NOITE_INGRESS=external`, only the authority uid since there's no Tunnel)
and hands out Noite's flat canonical preview host
(`<slug-prefix>-p-<hash8>.<base>`, SPEC-V2 §5.3). Custom claims stay pending
offline, so the lane proves the flat preview surface; Outer's custom-domain
decision path is covered by unit tests and its table, not floated here.

Use the **exact tag+digest** from the `noite-edge-contract` job in
`.github/workflows/ci.yml`. The edge and runner must support signed reports,
one-time look tokens and browser telemetry. For example:

```sh
OUTER_NOITE_EDGE_IMAGE=ghcr.io/ryuzcorp/noite:9b45fbf@sha256:64f38580770d2964897790a099685e77cf14907e29fb90cf4194836a99d9ee9c \
  e2e/noite-edge-fixture.sh up
source "$OUTER_NOITE_EDGE_STATE_DIR/fixture.env"
cargo test --locked --test noite_edge_contract -- --ignored --nocapture
e2e/noite-edge-fixture.sh down "$OUTER_NOITE_EDGE_STATE_DIR"
```

The script uses a unique compose project name, edge/store ports, volume and
a 0700 state dir (the runner API stays on loopback 8080 because Noite's
Caddy API upstream is fixed there; the script refuses a busy port), writes
the generated hook secret only to that dir's 0600 `fixture.env`, deploys
`e2e/noite-data-fixture`, creates a preview branch commit and a preview
target, and **asserts the live `/ready` proof** (bind, uid, netns, hosted
owner match) before the Rust run. It then polls the flat host until the
edge answers 503 (route present, hook socket not yet bound).

Probes: public live → 200 through the fleet; Outer `held` → 403; PIN wrong
and correct (303 + `__Host-outer-access`, then 200 with `private, no-store`
/ `Vary: Cookie`); app cookie survives while the reserved gate cookie is
stripped before the fleet; adults-only 451 + `__Host-outer-age`; flat
preview host challenge (proves `surface=preview` and the canonical label);
canonical `/.outer/access` vs reserved aliases; >8 KiB form → 413 before
the hook; the wrong-PIN ledger keys on the trusted `CF-Connecting-IP`, not
a plain XFF; WebSocket 101 + echo through the same authorized path. The
test also attests the real `/ready` proof itself and proves a mismatched
bind is refused. It does not require the production CDN: cache assertions
are origin headers only.

The telemetry probe checks the script on a browser navigation, signed beacon
decisions, error read-back through a project grant and the operator opt-out.
CI always runs this job. Locally it needs host networking, permission to
manage nft rules and a free loopback port 8080.

## Cache and exposure gate (blocks deployment)

Do not enable this hook or the phase-3 forward until every item below is
verified on the affected hosts:

1. Cloudflare does not cache app responses for a gated project before the
   hook is live. Purge every host (tenant bases plus verified custom
   claims) when a gate or the hook is enabled, and add an explicit zone
   bypass rule keyed to the project hosts if a cache rule can override
   origin headers. Verify `cf-cache-status` is `BYPASS`/`MISS` on a gated
   path on each host kind, including a custom hostname that was already
   active.
2. Gated and hook-authorized responses carry `private, no-store` and
   `Vary: Cookie`; challenges are never cached. The challenge path
   (`/.outer/access`) and every reserved `/.outer/*` path bypass cache.
3. The gate cookie pair reaches only the decision server: Noite strips the
   reserved names before the fleet, and the app's own cookies never reach
   the hook. Test an app cookie plus the gate cookie together.
4. Outer's serving state is authoritative: a held/suspended/stopped app is
   denied by the hook and never forwarded, and changing the gate purges
   the project's hosts before the next request.
5. The forward preserves `Host`, overwrites both `CF-Connecting-IP` and
   `X-Forwarded-For` with the attested address (never passes inbound
   values through), and fails closed when the edge is unreachable or
   times out.

Until the gate passes, keep `OUTER_NOITE_EDGE` unset (noite apps then fail
closed rather than being served by mistake) and do not arm the Noite hook.

**Hosted storage and request caps are enforced.** The hourly sweep
(`check_storage`, `crates/outer/src/limits.rs`, hosted branch) consumes
Noite's usage feed for hosted apps and never sizes their local paths.
At the `3493685` pin both storage gauges exist: `d1_bytes` is the
authoritative logical D1 size (background sample, trusted only while
its `sampledAt` is fresh within 2 h — `fresh_gauge`/`FRESH_MS` in
`crates/outer/src/platform/usage.rs`) and `r2_bytes` is the live
current-hour R2 measurement. `durable_bytes` remains engine/DO and
other non-R2 fleet bytes, never a D1 size, and is never read as D1.
A fresh sample over its plan cap freezes storage. A freeze clears
only when *both* fresh D1 and R2 samples are at or under the plan
caps; when neither gauge yields a fresh sample the sweep preserves
the current decision, so a stale or missing gauge neither clears a
freeze nor raises one falsely. In-runtime writes are sweep-enforced,
so they can burst past a cap within the hourly sweep window (at most
about an hour) before the freeze lands. The Console R2 upload additionally
refuses prospectively under the per-app mutation lock when an
authoritative paginated listing of every bucket plus the upload's net
new bytes would pass the plan cap (a same-key replacement is credited
its existing size from the same scan; a failed plan read or listing
returns a temporary error, never a guess). Request caps stay soft per
spec §3 and are enforced Outer-side only: `plan_limits` in
`crates/outer/src/platform/settings.rs` sends `monthlyCap: 0` to Noite —
its edge treats `0` as uncapped, while a null would keep any previously
propagated hard cap (Noite's `service::limits::set` keeps the stored
value on `None`) — and the policy reconcile's full pass (at boot, then
every 10 minutes) rewrites existing projects still carrying a plan
number. The hourly `check_requests_caps` adds the hosted feed's monthly
`requests` totals to the soft-cap email
path; a hosted app is never paused for passing it. The account summary's
`storage_peak_bytes` (largest single app footprint this month, as the
console labels it) is the larger of the native peak and the hosted
same-window `d1_bytes + r2_bytes` peak (gauges are never summed across
windows or apps); `egress_bytes_month` stays native-only because the feed has
no egress kind. Hosted build minutes count toward the same daily cap
as native builds: `check_build_quota` sums the native charge plus
today's hosted `build_ms` attempts from the feed (see below). The feed
is consumed on the hourly sweep and on a separate 5-minute ticker
(`FEED_TICK_INTERVAL` in `limits.rs`, serialized by one guard), so
build admission reads attempts at most ~5 minutes stale rather than an
hour; the cadence is not shorter because every tick makes Noite
re-measure the live `r2_bytes` prefix per project.
Usage attribution deliberately keeps `noite_project_owner`
rows after an app is deleted so a late record still charges its last
owner; `apply_page` in `platform/usage.rs` prunes those rows on the
same 35-day retention horizon as `app_usage_record`.

**Hosted build measurements feed admission.** On `feedVersion: 3` the
usage consumer also reads the optional `builderMs` on a stable `build_ms`
attempt — Noite's persisted tenant builder-stage time (CI workflow, package
install and build command). It is stored beside, never derived from, the
attempt's `value`, which remains admission-to-terminal wall clock. `0` is a
measured sub-millisecond stage; an absent field is unknown, and an older or
omitted replay cannot clear a stored measurement. Build-minutes admission
charges the measured `builderMs` when present and falls back to the
wall-clock `value` when absent (unknown is never silently zero; the
fallback overcharges queue time for pre-v3 or crashed attempts), summed
with the native charge against the plan's daily cap. The day an attempt
spends is its record `window` day (event time), not the day the sweep
landed it; owner stays application-time, as above. The first v3 page after a v2 cursor replays once
from Noite's default 24 h lookback, so measurements inside that window
behind the cursor are recovered; older history is not backfilled.
Migration 0013 resets only a stale v3 capability marker left by a v2
consumer and leaves the cursor and records in place. Usage records remain
at-least-once; the attempt id makes a replay idempotent.

## Config surface (hosted apps)

A hosted app's settings go through the same MCP tools and console cards as
native; only the backend changes:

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
  rules. A hosted claim is `pending` with `_noite-challenge.<host>` TXT
  ownership; `verified` maps to the card's `active`. Console Refresh and a
  repeated `set_domain` re-run verification, surfacing Noite's DNS hint.
  The domain listing (`NoiteSettings::list_domains`) is manager-first:
  on the 3493685 pin the service bearer's `instance:domains` scope
  satisfies the read gate and the rows carry the pending token plus
  the server DNS hints (`challengeName`, and `cnameTarget` when
  `NOITE_CF_FALLBACK_HOST` is configured), which Outer prefers over
  its derived/local values. That listing only ever serves owner-gated
  callers (console `owner_app`, MCP `set_domain` and the `open_app`
  domain include) and the internal policy reconcile, which never
  renders tokens — a collaborator never receives the manager token,
  and Outer must not reuse the listing for a collaborator-facing read.
  On older pins (beta.3 and earlier, e.g. a rollback) the manager
  read is refused (403: the gate there is `project:read` only), and
  the listing falls back to the pre-existing per-project
  `project:read` mint — no wider grant, claim without token, hints
  derived locally. Only that 403 falls back; every other refusal
  propagates. Refresh's idempotent re-claim on a failed verify stays
  as the older pins' way to re-show the instructions.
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
body) because the pinned `/api/v1` bodies cannot carry one yet. Do not
auto-retry a timed-out write: these routes are replay-safe by construction
(env upsert by name, re-claimed domain, full-replacement limits), but a lost
response is reported, not retried blindly.

Current Noite `/api/v1` gaps, with the narrow fix requested upstream:

- Domain DNS hints and the manager domain read landed in the
  3493685 pin (Noite `10994b58`: `instance:domains` satisfies
  `GET .../domains`, rows carry `challengeName` and optional
  `cnameTarget`). Outer consumes them on that pin and
  derives/falls back on older pins (see Custom domains above); no
  further upstream change is requested for domains.
- `AddDomainBody`, `SetEnvBody`, `PutLimitsBody`, `PutStateBody` have no
  `idempotencyKey` field. Accept one on each body.
- `CreateProjectBody` has no initial limits/state (Noite's `NoiteInitPolicy`
  adds it on a later pin). Until that pin lands, Outer reconciles with a
  separate read-then-`PUT`.

## Custom-domain Cloudflare prerequisites (operator)

Custom-domain CF registration is Noite-side and optional. Until the
operator sets the pair below, Noite keeps the TXT-proof flow, registers
no CF custom hostname and purges nothing — exactly today's production
behavior. Configure in `/srv/outer-noite/noite.env` (see
`deploy/noite.env.example`), then recreate the runner (compose renders
empty strings for unset values, and Noite treats empty as unset):

- `NOITE_CF_API_TOKEN` + `NOITE_CF_ZONE_ID` — set together or not at
  all (Noite refuses to boot with only one). The token is scoped to
  ONE zone with exactly two permissions: Zone → Custom Hostnames →
  Edit and Zone → Cache Purge → Edit. No DNS Edit (Noite never edits
  DNS records; the app owner publishes the CNAME/TXT at their own
  provider), no Account permissions, no global API key. Capabilities
  used: create/poll/delete `custom_hostnames` on the zone, and
  `purge_cache` by hostname on state changes (best-effort, warn-only).
- `NOITE_CF_FALLBACK_HOST` — the fallback-origin hostname custom
  hostnames CNAME to (a bare DNS hostname; Noite refuses to boot on a
  malformed set value). Prerequisites on the zone: Cloudflare for SaaS
  is configured with that fallback origin, and its DNS record exists
  pointing at the host's loopback edge. The 3493685 pin consumes this
  variable and serves it as `cnameTarget`; older pins ignore it, so
  keep `OUTER_NOITE_CNAME_TARGET` set in Outer's env as the fallback
  (it is harmless once the server value proves out — the server value
  always wins when present).

**Instance master key backup.** Sealed env secrets are encrypted under
the instance master key the runner generates at `<data dir>/master.key`
(`noite-data` volume, mode `0600`) unless `NOITE_MASTER_KEY` is set in
the env. Do not set it in the hosted compose env: back the generated
file up *with* the volume (encrypted, offline). Losing or replacing it
after secrets are sealed strands every sealed row — Noite fails closed
(`MissingKey`/`KeyChanged`) rather than silently generating a fresh
key. Restores must bring the SQLite DB and `master.key` back together.

## Sidecar pin sync

`deploy/release.sh` releases Outer only; it does **not** sync
`deploy/noite.compose.yaml` to outer-vps. The repo file is the source
of truth and the host copy (`/srv/outer-noite/noite.compose.yaml`) is
installed by hand:

```sh
install -m 0644 deploy/noite.compose.yaml /srv/outer-noite/noite.compose.yaml
docker compose --env-file /srv/outer-noite/noite.env \
  -f /srv/outer-noite/noite.compose.yaml pull
docker compose --env-file /srv/outer-noite/noite.env \
  -f /srv/outer-noite/noite.compose.yaml up -d
```

Every pin bump (compose image tag+digest, mirrored in the
`OUTER_NOITE_EDGE_IMAGE`/canary env in `deploy/NOITE-HEADLESS.md` and
CI) and every env/compose wiring change must be re-copied this way, or
the sidecar silently keeps running the old pin/env. The CF variables
above are wired into the repo compose now but only take effect on the
host after this sync; the repo pin (3493685) already consumes them,
while a host still running beta.3 ignores `NOITE_CF_FALLBACK_HOST`
until it syncs and pulls.

## Hosted lifecycle policy

Migrations 0011 add `app_hosted_policy`, `app_hosted_domain`,
`noite_usage_cursor` and `app_usage_window`. Every policy input marks a
generation in the same SQLite transaction as its local change:

- plan downgrade (`plan_downgrade`) and re-upgrade (`set_pro`);
- ownership transfer and the over-limit stop it may apply;
- ban, admin suspend/restore, crawl hold/suspend/lift and review restore;
- inactivity expiry and restore;
- custom-domain add/verify/remove (`*_tracked`).

One reconcile owner (`platform::policy` sweep, every 30 s, inside the
handoff-delayed writers) then applies, in order: `outer.owner`/`outer.app`
labels, the effective state from `apps::serving::noite_state` (the same
precedence as the proxy: expired > suspended > held > stopped/paused >
live), plan limits and `indexPolicy`, pending custom-domain removals, the
verified custom hosts at the new generation, and finally
`ready_generation = generation` and `applied_index` via CAS.
`generation != ready_generation`, or an `applied_index` that differs from
local visibility, is the pending predicate: the edge denies while either
is true, so tightening to `noindex` does not wait for Noite's route push.

- **Downgrade/transfer:** hosted custom claims are removed, visibility
  becomes `unlisted`/`noindex`, plan limits are pushed, and an over-cap app
  is set to `suspended`. Native Cloudflare/fleet/store calls are skipped
  for `platform='noite'` rows; the durable policy row is the retry.
- **Moderation/expiry/stop:** the local row changes first, so the proxy and
  the edge decision server deny immediately; Noite's state is best-effort
  and reconciled if unavailable. Noite has no "stopped"/"paused" page, so
  those map to `suspended`; `held` and `expired` map directly.
- **Edge gate:** the edge decision server must call
  `platform::policy::authorize_host(pool, app, host, surface, bases)`
  before any cookie/access decision. It denies a hosted app whose
  generation is pending, whose serving decision is not `Live`, or whose
  host is not positively owned at the ready generation. A custom host also
  needs the current owner to be Pro, so a downgrade or transfer denies the
  claim immediately, before Noite drops it. `flat_preview_matches` is the
  one flat preview matcher.

**Activation blockers (do not point ingress at Noite yet):**

- The edge decision server with `authorize_host` must be deployed and
  live-proven; until then Outer's proxy is the only ingress and direct
  Noite hosts could bypass the policy.
- Full billing for hosted apps is not yet enforced from the usage feed
  (build-minutes admission is enforced from `build_ms`/`builderMs`; see
  above). Storage freezes from the `d1_bytes` and `r2_bytes` gauges,
  the Console upload's prospective R2 gate, and Outer's soft request-cap
  emails are enforced; Noite's hard `monthly_cap` is deliberately sent
  as `0` (uncapped), never the plan number.

`OUTER_NOITE_DOGFOOD` gates automatic creation only. The admin command
`outer admin platform <slug> noite` can move a never-deployed app outside
that list, so operators must apply the same activation restrictions. A
switch now refuses while the app has local secrets or a native domain claim
(their values cannot be copied), and a switch back to native refuses while
the hosted project has env/secrets (their values cannot be read back).

## Bootstrap the service grant (on the Noite host)

The bearer is a service-principal instance grant with exactly the 7 closed
scopes — never `instance:admin`, never `project:sandbox`:

```sh
principal_json=$(noite-runner admin principal create --kind service --display "outer-prod")
principal_id=$(printf '%s\n' "$principal_json" | sed -n 's/.*"principal_id": "\([^"]*\)".*/\1/p')
# Explicit --ttl-secs: omitting it mints a never-expiring grant. CI uses a
# short TTL; prod should bound the lifetime and rotate on cadence.
# `grant create` prints JSON: extract the bearer (same as the
# noite-contract CI job does) — the file must hold only the bearer, never
# the JSON (Outer refuses to boot on a file starting with `{`).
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
minted from this one. (That is the whole service-grant rationale: one
instance credential bootstraps per-action scoped credentials.)

Per user action Outer mints a short-lived project grant (`POST /api/v1/grants`,
TTL 900 s, cached until expiry per project/scope-set/label with the real
remaining lifetime) and uses it for that action's calls only. Concurrent
actions on one key share a single wire mint; other keys never wait on it.
Mint + use are audited on the Noite side.

Rotate by minting a new grant (new `--label`, e.g. `outer-prod-2`),
extracting its bearer to a temp file in the same directory, `chmod 600`,
atomically renaming it over the grant file, and restarting Outer; then
revoke the old grant (`noite-runner admin grant revoke --id <id>`).

## Operate

Everything in this section exists in slice 1:

- `outer admin platform <slug> noite|native`: move one app between backends.
  Both directions refuse apps with deploy history (deploys or a recorded tip
  sha): without the phase-4 mover the switch would orphan fleets, git history
  and data. `noite` provisions the hosted project (`outer.owner` label at
  create, `outer.app` patched after) and rechecks deploy history afterwards:
  a deploy queued mid-switch is compensated (the hosted project is deleted
  again) and refused. `native` deletes the hosted project first, then clears
  the row and the in-memory copy together.
- Project identity on Noite is labels: `outer.owner=<outer user id>` and
  `outer.app=<outer app id>`, resolved via `GET /api/v1/projects?label=…`.
- Deletes stay complete: app delete, the billing and inactivity sweeps, and
  failed seeds all delete the hosted project best-effort (warn, never fail;
  404 counts as done).

## Later slices

- Implemented in this slice: the edge decision server
  (`crates/outer/src/platform/edge.rs`) and the phase-3 forward of live
  noite-flagged app hosts (HTTP streaming, WebSocket upgrades, Host
  preserved, attested client IP). Both stay behind the cache/exposure gate
  above.
- Implemented across the read/write slices: code reads (slice 2) and the
  write tools (commit, stage, check, ship, deploy_status, rollback,
  add_example) route through the platform, and data/config/observe have
  their own adapter slices (see the deltas below).
- Still planned: console rewiring, Noite usage-feed quota inputs, moving
  the ingress rule, and proxy-forwarded Outer gates (visitor-gate/password,
  adults-only, private/locked, storage freeze) until forwarding lands.

## Read deltas (slice 2)

Same output shapes, thinner data — all verified against Noite main
(`apps/runner/src/host/forge.rs`, openapi `v2.json`):

- History `message` is the subject only: `GitCommitSummary` carries `subject`
  but no body (`%s` in `log_format`). `commit_detail.message` is rejoined
  as `subject + "\n\n" + body` (≈ `%B`), matching the native reader.
- History `head` is the page tip (first commit of the page) rather than the
  branch tip: with `skip > 0` it names the commit the page starts at, while
  native always names the branch tip.
- Diff/compare is three-dot: Noite's `GitCompare` diffs
  `merge-base(base, head)..head` (commits only on `head`), while native
  diffs the two-dot range `base..head`. With a divergent base the file list
  and patch can differ: comparing `from=B, to=A` where A precedes B answers
  no files on Noite (nothing is only on the older side) where native shows
  the reverse diff. This also shapes `open_app(sha=A, changed_since=B)`
  and console "compare with live" when live is older.
- Console `code/diff` `parent` is the detail summary's first parent (null
  for a root commit) — real Noite data, not a placeholder.
- `open_app` tree `lines` are null: `TreeEntry` has no per-file line
  counts, so there is nothing to sum.
- Empty hosted repo: MCP history answers `(no commits)`; tree/file reads
  404 `not_found` with Noite's message.
### Noite follow-ups (needs a Noite change, not Outer)

1. `body` on `GitCommitSummary` (`GET /api/v1/projects/{id}/history` and
   `GitCompare.commits`): the server already runs `%B` for the detail
   endpoint (`commit_body` in `forge.rs`) — exposing the same string on
   summaries would let history messages match native verbatim.
2. Per-file line counts on `TreeEntry` (`GET /api/v1/projects/{id}/tree`,
   e.g. `lines: Option<u64>` for text files): would let `open_app` report
   tree line counts for hosted apps. Heavier to serve — acceptable to keep
   the null delta if Noite declines.
3. Read-scoped archives (`POST /api/v1/projects/{id}/archives`): the endpoint
   lives under the `project:deploy` scope, so every export mints a deploy
   grant. Honoring `project:read` for archive mints would let read-only
   exports stop borrowing a write scope.
4. Two-dot compare (`GET /api/v1/projects/{id}/diff`): the endpoint always
   diffs `merge-base(base, head)..head`. A two-tip mode (an explicit flag
   or a `..` spelling alongside `...`) would let the shared diff/compare
   match native verbatim for divergent bases.


## Write deltas (slice 3)

`check`, `ship` (+ `discard`), `deploy_status`, `rollback_to` and
`add_example` route through the platform for Noite apps with identical
output keys. Verified against Noite main (`api/farol_commits.rs`,
`api/farol_projects.rs`, `api/farol_ops.rs`, `host/forge.rs`,
`host/loop.rs`, `deployment_target/store.rs`):

- `ship` lands ONE `main` commit whose tree is the draft's tree and whose
  message is the ship message (`copyTreeFrom`, CAS'd on the main tip the
  call read). No draft ref is force-moved, so the landed message is the
  agent's, not `stage: N file(s)`, and a retry after a lost response
  cannot rewrite the tip. The commit deploys on its own through the
  notify path; `ship` then joins the production attempt for that sha and
  triggers only when none exists, so there is exactly one deploy. An
  empty diff between main and the draft means a previous ship already
  landed: `ship` finishes without a second commit.
- A main that moved under the draft rebuilds the full local op list on
  the fresh tip under a NEW draft id and ships that tree; the stale
  draft is deleted only after the ship commit succeeds. Ops that no
  longer apply answer `conflict` with the current sha and keep the local
  draft. The local draft is cleared before the deploy wait, so a deploy
  error never strands a draft that a retry would rebuild.
- `stage` stores cumulative ops locally from the recorded main base and
  commits content computed from that base while parenting (and CASing)
  on the exact draft tip it read. The local draft is saved only after
  the server accepts the commit. This needs Noite's atomic draft advance
  (assigned separately); on a pin without it, a second stage is refused
  `tip_moved` instead of silently rebasing. A brand-new local draft
  first deletes a leftover server ref so it can never parent on ops the
  local draft no longer tracks.
- Idempotency keys are derived from the request (app, caller, base,
  parent, changes; stage/ship/rebuild/deploy), not random: a client retry
  after a dropped response replays the same commit/attempt instead of
  reporting a false `tip_moved` or creating a second deploy.
- `commit`, `add_example` and a rollback's restore commit use the same
  join (publishing main notifies the tip), so every write path answers
  with the one production deployment of its sha.
- A draft-only sha is invisible to sha-based tree/file reads
  (`resolve_user_ref` allows only commits a branch or tag reaches), so
  `check {diff: true}` names `refs/drafts/<id>` for the head.
- `patch` commits fetch the old-side blobs the patch reads (modify,
  delete, rename source) through the shared commit parser; adds fetch
  none. Unified and Codex `*** Begin Patch` blocks both work. The
  materializer refuses a tree cut by the server's 5,000-file listing cap
  instead of silently materializing a partial tree.
- `check` uses the approved non-serving build operation
  (`POST …/builds`, `GET …/builds/{id}`, `GET …/builds/{id}/log?offset=N`):
  a real install/build/typecheck/test run that never creates a preview
  target and never moves the serving tip. Status is
  `queued|running|success|failed|stale`; `stale` re-runs, an expired
  receipt (410 `build_receipt_expired`) is a typed conflict. On a pinned
  image without the route (404/405), `check` answers a typed
  `unsupported` and never falls back to publishing a preview;
  `check {diff: true}` still returns the staged diff with
  `check.status = "unsupported"`. `build_ms_charged` is 0 (Noite meters
  the build) and `lockfile_refreshed` is false.
- `deploy_status` scopes both the no-id latest and the recent five to the
  requested surface (`preview: false` = `sourceRef: production`, `true` =
  everything else) and writes `recent` into `structuredContent`, like
  the native branch. An attempt id is refused when its `sourceRef` is on
  the other surface.
- `rollback_to` matches the target by sha prefix over the *production*
  attempts (server-filtered by target id, walked by the exact keyset
  cursor; a preview build can neither block the rollback nor supply an
  undeployable preview-only sha). A target qualifies when its attempt is
  `success` **or** was `superseded`: Noite closes an older target
  generation as `superseded` when a newer deploy advances it. That may be
  a previously served deploy OR an unserved queued attempt closed by the
  advance — Noite does not expose a served flag on the attempt, so
  `superseded` is accepted as a candidate and the restore deploy still
  builds that commit's tree. A host-interrupted `stalled` run does not
  qualify, and matching dedupes to distinct commit shas so a second
  rollback to the same sha is unambiguous. "Already serves" is decided from the production attempts,
  because Noite's response policy genericizes plain-text 4xx reasons. The
  server pins the rejected tip and drives the restore through the deploy
  path, so the answer carries the deployment to poll (`id`).
- `add_example` plans from backend reads (one listing plus one read per
  touched file). `bun.lock` over the hosted read cap reads as missing
  (falls back to the package.json range); any other truncated file fails
  loudly. A truncated listing refuses the apply: migration numbers
  cannot be proven free past the server's 5,000-file cap.
- `create_app` for a dogfood (hosted) app builds the template seed on a
  named draft (batched under Noite's 100-write / 25 MiB cap, text over
  256 KiB rides base64, deterministic keys so a retry replays) and
  promotes it ONCE, so batching never boots an intermediate seed. The
  hosted repo is never empty, the create result/deploy join uses the
  returned hosted seed sha (never the local mirror), and the seed
  attempt is joined, not triggered twice. `ops::create_app` refuses
  dogfood accounts, and `admin platform … noite` refuses a native repo
  with commits rather than stranding its template.
- `stage` sends only the current call's ops (the draft-tree delta)
  against the draft ref, so cumulative delete/move/rename no longer
  replay; the local draft keeps the cumulative list for ship's rebase.
  A tip that moves after a dropped response is reported as ambiguous
  instead of re-applied. The plan build-minute guard runs before hosted
  `check`, whose 404/410 build states map to typed errors.
- CAS mapping: a stale parent is the coded `tip_moved` 409; a stale blob
  pin is the coded `blob_conflict` 409. Plain 4xx refusals are
  genericized by Noite's response policy, so callers decide from the
  status plus the attempts they already read, never from message text.
- `commit {preview: true}` keeps its Pro gate on both backends and uses
  ONE stable preview draft ref per (app, account), so Noite reuses one
  preview environment instead of leaking one per call (the 5-per-app
  cap). Each commit replaces the tree (content from main base, parented
  on the preview tip), so a refresh shows the new change only. The ref is
  account-owned and is never deleted to free a slot; the current Noite
  contract exposes no preview expiry/cancel endpoint, so Outer does not
  destroy a live draft or preview out of band. `check` no longer creates
  or deletes preview targets at all.

## Troubleshoot

- Outer refuses to boot with the Noite env set: the grant file is missing,
  unreadable, empty, or holding JSON instead of the bare bearer. Check the path and mode (`0600`, owned by `outer`).
- `noite refused (…)` in logs: the message comes from Noite's
  `{code, message}` body. 401/403 on every call usually means the service
  grant was revoked or lost a scope — re-mint with all 7 scopes. 429 past
  60 mints a minute per principal means the grant cache is bypassed
  somewhere; report it, don't raise the limiter.
- Contract drift (new Noite pin behaves differently): the fail-before probes
  in `crates/outer/tests/noite_contract.rs` codify the wire contract (label
  filter, idempotency key, project delete, re-create after delete, grant
  mint cache, sandbox/mint refusals). Run them against the candidate Noite
  before re-pinning `e2e/noite-contract.compose.yml`.
