# Hosted Noite backend (stack spec §7 phase 3)

Outer keeps every app on the local fleet/git/store by default (`native`).
Setting `OUTER_NOITE_GRANT_FILE` opts into the hosted Noite backend for
dogfood accounts: their new apps are created on Noite (`platform='noite'`)
through the loopback `/v2` API, while everyone else stays native with zero
behaviour change.
 
## Configure

`deploy/outer.env.example` documents the four knobs; all live in
`/srv/outer/outer.env` on prod when the hosted backend is enabled:

| Variable | Meaning |
|---|---|
| `OUTER_NOITE_API` | Hosted Noite `/v2` base (default `http://127.0.0.1:8080`). Loopback only (`127.0.0.1`, `::1`, `localhost`): anything else refuses to boot, so the service grant never travels to a remote host. |
| `OUTER_NOITE_GRANT_FILE` | File holding only the service-grant bearer (default unset: native-only). Prod: `/tls/noite-grant` in the container, i.e. `/srv/outer/tls/noite-grant` on the host (the existing read-only `:ro` mount). |
| `OUTER_NOITE_DOGFOOD` | Accounts whose new apps are created on Noite (comma-separated account ids, default empty: no dogfood). Until the phase-3 gate passes this is the owner's account(s) only. |
| `OUTER_NOITE_OBJECT_ENDPOINT` | Origin (scheme, host and port) of the presigned snapshot downloads Noite returns: set it to Noite's `S3_PUBLIC_ENDPOINT`. Outer refuses a download URL from any other origin and refuses downloads entirely while unset (listing, creating and restoring snapshots still work). |

Setting `OUTER_NOITE_API`, `OUTER_NOITE_DOGFOOD` or
`OUTER_NOITE_OBJECT_ENDPOINT` without the grant file refuses to boot: a
half-configured Noite backend must fail loudly, never silently run unscoped.
A non-loopback `OUTER_NOITE_API` refuses too, even with the file set. The
API client and the presigned-download client both disable redirects, so no
service grant or download request follows a 3xx to another origin.

**Hosted storage caps are not live yet.** The hourly storage sweep still
sizes the local `fleets/<slug>/` paths, so it cannot see hosted D1/R2 bytes
and would unfreeze a frozen hosted app; it must learn Noite's usage feed
before hosted plan caps or billing are trusted. Treat hosted storage limits
as informational until that cutover lands. Do not substitute the usage
feed's `durable_bytes` for D1 bytes: that kind is not D1-only.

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

Per user action Outer mints a short-lived project grant (`POST /v2/grants`,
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
  `outer.app=<outer app id>`, resolved via `GET /v2/projects?label=…`.
- Deletes stay complete: app delete, the billing and inactivity sweeps, and
  failed seeds all delete the hosted project best-effort (warn, never fail;
  404 counts as done).

## Later slices

- Planned, not yet implemented: deploy/commit/data/observe through the
adapter, proxy forwarding (Outer-side gates such as visitor-gate/password,
adults-only, private/locked and storage freeze stay enforced in Outer until
then), console rewiring, and Noite usage-feed quota inputs.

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

1. `body` on `GitCommitSummary` (`GET /v2/projects/{id}/history` and
   `GitCompare.commits`): the server already runs `%B` for the detail
   endpoint (`commit_body` in `forge.rs`) — exposing the same string on
   summaries would let history messages match native verbatim.
2. Per-file line counts on `TreeEntry` (`GET /v2/projects/{id}/tree`,
   e.g. `lines: Option<u64>` for text files): would let `open_app` report
   tree line counts for hosted apps. Heavier to serve — acceptable to keep
   the null delta if Noite declines.
3. Read-scoped archives (`POST /v2/projects/{id}/archives`): the endpoint
   lives under the `project:deploy` scope, so every export mints a deploy
   grant. Honoring `project:read` for archive mints would let read-only
   exports stop borrowing a write scope.
4. Two-dot compare (`GET /v2/projects/{id}/diff`): the endpoint always
   diffs `merge-base(base, head)..head`. A two-tip mode (an explicit flag
   or a `..` spelling alongside `...`) would let the shared diff/compare
   match native verbatim for divergent bases.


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
