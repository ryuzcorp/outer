# Hosted Noite backend (stack spec §7 phase 3)

Outer keeps every app on the local fleet/git/store by default (`native`).
Setting `OUTER_NOITE_GRANT_FILE` opts into the hosted Noite backend for
dogfood accounts: their new apps are created on Noite (`platform='noite'`)
through the loopback `/v2` API, while everyone else stays native with zero
behaviour change.

## Configure

`deploy/outer.env.example` documents the three knobs; all three live in
`/srv/outer/outer.env` on prod:

| Variable | Meaning |
|---|---|
| `OUTER_NOITE_API` | Hosted Noite `/v2` base (default `http://127.0.0.1:8080`). |
| `OUTER_NOITE_GRANT_FILE` | File holding the long-lived service-grant bearer. Unset = native-only. The file must be readable by the `outer` user and mode `0600`; the bearer is never logged. |
| `OUTER_NOITE_DOGFOOD` | Comma-separated account ids whose new apps go to Noite. Empty = none. Until the phase-3 gate passes this is the owner's account(s) only. |

Setting `OUTER_NOITE_API` or `OUTER_NOITE_DOGFOOD` without the grant file
refuses to boot: a half-configured Noite backend must fail loudly, never
silently run unscoped.

## Bootstrap the service grant (on the Noite host)

The bearer is a service-principal instance grant with exactly the 7 closed
scopes — never `instance:admin`, never `project:sandbox`:

```sh
principal_json=$(noite-runner admin principal create --kind service --display "outer-prod")
principal_id=$(printf '%s\n' "$principal_json" | sed -n 's/.*"principal_id": "\([^"]*\)".*/\1/p')
noite-runner admin grant create \
  --principal "$principal_id" \
  --scope instance:projects --scope instance:limits --scope instance:state \
  --scope instance:domains --scope instance:usage --scope instance:grants \
  --scope instance:audit \
  --instance --label outer-prod > /srv/outer/noite-grant
chmod 600 /srv/outer/noite-grant
```

Per user action Outer mints a short-lived project grant (`POST /v2/grants`,
TTL 900 s, cached to ~80% of TTL per project/scope-set/label) and uses it
for that action's calls only. Mint + use are audited on the Noite side.

Rotate by creating a new grant (new `--label`, e.g. `outer-prod-2`),
writing it over the file, and restarting Outer; then revoke the old grant
(`noite-runner admin grant revoke --id <id>`).

## Operate

- `outer admin platform <slug> noite|native`: move one app between backends.
  Both directions refuse apps with deploy history (deploys or a recorded tip
  sha): without the phase-4 mover the switch would orphan fleets, git history
  and data. `noite` provisions the hosted project (`outer.owner` label at
  create, `outer.app` patched after); `native` deletes the hosted project
  first.
- Project identity on Noite is labels: `outer.owner=<outer user id>` and
  `outer.app=<outer app id>`, resolved via `GET /v2/projects?label=…`.
- Gates with no Noite counterpart (visitor-gate/password, adults-only,
  private/locked, storage freeze) stay enforced in Outer's forwarding path;
  Noite knows only `state` + `indexPolicy`. Quota inputs come from the Noite
  usage feed (`GET /v2/usage`); pre-forward caps stay as defense in depth.

## Troubleshoot

- Outer refuses to boot with the Noite env set: the grant file is missing,
  unreadable, or empty. Check the path and mode (`0600`, owned by `outer`).
- `noite refused (…)` in logs: the message comes from Noite's
  `{code, message}` body. 401/403 on every call usually means the service
  grant was revoked or lost a scope — re-mint with all 7 scopes. 429 past
  60 mints a minute per principal means the grant cache is bypassed
  somewhere; report it, don't raise the limiter.
- Contract drift (new Noite pin behaves differently): the fail-before probes
  in `crates/outer/tests/noite_contract.rs` codify the wire contract (label
  filter, idempotency key, project delete, grant mint cache, sandbox/mint
  refusals). Run them against the candidate Noite before re-pinning
  `e2e/noite-contract.compose.yml`.
