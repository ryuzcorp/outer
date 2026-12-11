# App migration journal and fence (stack spec §7 phase 4)

**Status: journal + native export + operator move/cutover.** The journal is
the durable state the per-app move uses. `outer admin app export SLUG`
certifies one app's native source and writes a
`noite-transfer-manifest-v1` artifact; `outer admin app move SLUG` creates a
held Noite destination, imports that artifact under a stable operation key,
then activates and verifies the destination before pointing Outer's row at it.
There is no MCP tool or console route. Nothing runs unless an operator invokes
a command for one slug, and source data is never deleted.

Migrations `0014_app_migration_journal.sql` through
`0018_destination_write_uncertainty.sql` add:

| Object | Purpose |
|---|---|
| `app_migration` | One row per operation: `operation_id` (UUID), app/slug, destination platform and project id/labels, phase, source/fence epochs, manifest digest, actor uid/host, owner lease fields, timestamps. No secrets, env values, ciphertext, object bodies or presigned URLs. |
| `app_migration_event` | Append-only phase log with a timestamp and a short detail. |
| `app_migration_effect` | Idempotent external-effect log keyed by `(operation_id, effect_key)`. A resumed operation checks this key instead of repeating a completed effect. |
| `app_write_lease` | Admission leases a writer holds until its final write. The fence drains by waiting for non-expired leases. |
| `app_data_intent` | One create-only row per admitted native console R2 `put`/`delete`, armed in the same immediate transaction that re-reads `app.migration_state` and cleared only on a definitive acknowledgement (or a spawn failure). No key, bucket, body, credential or destination is stored. Migration `0017_app_data_intent.sql`. |
| `app.migration_state` | The durable admission marker: `none`, `migrating`, `complete` or `failed`. |

Migration `0018_destination_write_uncertainty.sql` adds
`app_migration.destination_write_uncertain_at`. `admin app move` commits it
**before the first import request** and again before the `PUT .../state
active` request, so a lost response, timeout or killed process cannot make a
destination look like it was never written. The fence clear/unfence CAS fails
closed on this column, a recorded `dest_project_id`, an import key or
receipt, `destination_activated_at`, the `activated`/`imported` phase, or a
destination write effect.

## Invariants

- A partial unique index allows **one nonterminal operation per app**.
  Re-creating with the same `operation_id` resumes the row (even while
  fenced); any other create while the marker is not `none` is refused, and a
  different id on an app with a live unfenced draft is refused.
- Phases move one step: `started -> fenced -> stopped -> exported -> imported
  -> activated -> completed`. `rolled_back` and `failed` are terminal from any
  active phase. The Rust machine and a SQLite trigger enforce the same edges;
  terminal rows never leave their phase.
- `app.migration_state` is flipped in the same transaction as the phase event.
  Once it is not `none`, `require_writable` returns `WriteDenied::Migrating`
  and `acquire_write_lease` refuses, from the server, the CLI or a background
  loop alike (they all read the same SQLite file).
- Only the claimed owner transitions a row. Claims carry an instance id and a
  generation; an expired owner is replaced only by an explicit compare-and-swap
  takeover, and takeover never advances a phase. A restarted server drops its
  predecessor's leases but keeps the fence and journal.
- Clearing the fence is an explicit operator action, allowed only from
  `rolled_back` or `failed`. It is one CAS on the exact
  `app.migration_operation_id`, so a retried clear cannot reopen an app whose
  fence now belongs to a newer operation; another live operation also blocks
  it. A live draft that has not fenced yet does not block the clear.
  `completed` keeps the source fenced.
- The same clear/unfence CAS fails closed whenever the journal shows a
  destination may have been written: any recorded `dest_project_id` (however
  `held`, empty or undeployed it looks), an import key or receipt, the
  `imported`/`activated` phase, `destination_write_uncertain_at` (committed
  before the first import request and before activation),
  `destination_activated_at`, or a destination write effect. This is a
  journal check, not a network probe: `held` is an edge-serving state, but
  Noite's deploy, D1 migration and data APIs do not consult it, a data grant
  can write without a deploy, and reads do not serialize with writes. Until
  Noite can issue a positive, durable never-writable barrier proof, no
  observation of `held` or an empty deployment list proves a destination was
  never written. The source then stays fenced pending verified reverse
  movement (not implemented) or that interlocked proof.
- A live operation clears its own fence under its claim (rollback). A
  **pure export** (`exported` with no destination, import key or receipt) is
  aborted with `outer admin app rollback --operation UUID` (one-step
  transition to `rolled_back`, then the same clear CAS). Any move-owned row
  is refused by that command and directed to `admin app move ... --rollback`.
  A
  terminal operation with no live claim (the export process is gone) is
  cleared with `outer admin app unfence --operation UUID`, which re-checks
  the marker identity, the absence of another live fenced operation, a
  drained `app_write_lease` table and the destination write evidence above.
  It never clears a live operation, a move-owned operation or a `completed`
  one, and it does not accept a Noite observation as a waiver. It abandons an
  uncompleted stop request and writes a journal event.
- Every serving wake is refused while the marker is not `none`: the request
  path (503 "being moved to another instance"), cron ticks (rows stay due),
  the always-on warm sweep and the deploy migrate step all go through
  `FleetManager::ensure_awake`, which consults the marker before spawning. A
  fenced app is only ever woken by the journal's own stop request
  (`ensure_awake_for_stop`), so a certified stop cannot be undone by a later
  wake.

## Native source export (`outer admin app export SLUG`)

This command produces the artifact Noite's verified importer (#450/#452)
consumes. It never imports, activates or deletes the source.

Configuration (env only; no value is logged or stored):

| Variable | Meaning |
|---|---|
| `OUTER_EXPORT_ENDPOINT` | Artifact store origin (bare `scheme://host[:port]`). |
| `OUTER_EXPORT_BUCKET` | Artifact bucket. |
| `OUTER_EXPORT_PREFIX` | Artifact root prefix (`exports/<slug>`; normalized, no `.`/`..`). |
| `OUTER_EXPORT_REGION` | Signing region (default `auto`). |
| `OUTER_EXPORT_ACCESS_KEY_ID` / `OUTER_EXPORT_SECRET_ACCESS_KEY` / `OUTER_EXPORT_SESSION_TOKEN` | Credentials scoped to the artifact root. |

Flags: `--operation UUID` targets/resumes one journal operation (default: the
app's live operation, else a new one); `--receipt FILE` also writes the
receipt JSON with mode 0600. The receipt also prints to stdout.

Phases and gates, in order:

1. `started`: refuse an in-flight deploy (`deploy.status` not terminal) or a
   pending `prefix_cleanup`; refuse a non-empty artifact prefix **before**
   fencing the source; then set the durable fence (`started -> fenced`).
2. `fenced`: write a stop request into the journal. The serving process (the
   only owner of the fleet child) wakes the source if needed, posts Cello's
   Preserve stop (`/shutdown?handoff=preserve`) and records the exit code.
   Every fleet runs with `--require-drain-proof` (Cello 0.3.9, the image pin):
   only exit 0 certifies; exit 4 is a Handoff and fails the operation. The
   fence and the operation stay in place on failure.
3. `stopped`: wait for every admitted write lease to drain (deploys take one
   for their whole run), refuse an in-flight deploy, refuse while any console
   R2 mutation intent is unsettled, and re-certify the journal's
   `stop_exit_code = 0` on the far side of the drain, then copy.
4. Copy: `fleets/{slug}/cells/**` (blank `own.json` per materialized cell at
   the source epoch), `r2/**`, `kv/blobs/**`, `kv/blobs-v2/**`, a
   `git bundle --all`, `project.json` (limits, state, plaintext env — Outer has
   none — and secret **names only**) and `manifest.json` last. Every object is
   hashed, uploaded with its preserved headers, and read back before it is
   recorded. A source object without `content-type` (a Cello LTX replica
   carrying only `litestream-timestamp`) is recorded, uploaded and verified
   with the documented `application/octet-stream` default; a content type the
   source does carry is preserved unchanged and no other header is
   synthesized. An unreadable owner record, an unsupported D1 declaration or
   a lossy metadata round-trip is a typed refusal: nothing is silently
   dropped.
5. Receipt: the manifest SHA-256 and size go to `app_migration`, the exact
   `ExportReceipt` JSON is stored too, and the operation reaches `exported`.
   A replay verifies the manifest in the artifact store and returns that
   receipt without copying anything.

### Console R2 mutation intents

This slice closes the native console R2 seam only. The console's bucket
browser calls `cello r2 put` / `cello r2 delete` directly against
`fleets/{slug}/r2/` through scoped credentials; stopping the fleet does not
settle a child that is already running. Every such mutation therefore passes
one choke point:

1. After local key/bucket/header validation and before the child starts, a
   create-only `app_data_intent` row is armed in one `BEGIN IMMEDIATE`
   transaction that re-reads `app.migration_state`. Only a `none` marker
   admits; `migrating`, `complete`, `failed` or a missing app refuses without
   starting a child. The console answers a typed `409 conflict` for a fenced
   app (`WriteDenied::Migrating`), not a store error.
2. A definitive child success deletes exactly that row. A spawn failure, the
   only failure that proves no request was sent, also deletes it. Every other
   outcome — timeout, signal, non-zero exit, dropped HTTP request, killed
   process, restart, lost response — leaves the row armed on purpose.
3. The export's `stopped` phase refuses while `COUNT(*) > 0`. `set_fence` is
   an immediate transaction guarded on `migration_state = 'none'` and `arm`
   re-reads the same marker, so whichever commits first orders the other: the
   fence is durable before the zero read, and no new intent can appear after
   it. A concurrent clear only means an already-admitted child got its
   definitive acknowledgement.

This is a hard block, not a resolution mechanism. A stuck row may represent a
write the store accepted with a lost response; no TTL, list/HEAD read,
unfence, resume or operator force-forget clears it, and this slice does not
claim whole-source atomicity. Resolving such an intent against the certified
snapshot remains an operator investigation outside this command; do not treat
an unfenced, serving app as certified. Hosted (Noite) R2 mutations are not
gated here: they have their own runner-side barrier in Noite #449.

D1 declarations come from the live deployed manifest's
`raw_metadata.bindings` (the same reader the migrate order uses). Each
declaration maps to Cello's `__D1Database:<hex>` cell by canonical identity
(`database_id` when set, else `database_name`); the bytes are the exported cell
objects, and the importer performs the detached `cello d1 export` +
`integrity_check` at cutover.

The certificate is per operation and is bound to the artifact
endpoint/bucket/prefix in `app_migration.dest_labels`; a resume with a
different destination is refused. The receipt's `fenceId` is
`outer:<operation uuid>` and its `operationKey` is
`outer-export-<operation uuid>`; an importer must be given those exact values.

### Crash and resume

- A crash before the fence leaves the source writable; rerun with the same
  `--operation`.
- A crash after the fence keeps the source fenced. Rerun with the same
  `--operation`; an expired owner lease is taken over by the explicit CAS and
  the run continues from the recorded phase.
- A crash during the copy leaves planned objects in the prefix. A resume
  verifies every object against the source, reuses matching ones (no second
  copy) and repairs only missing or mismatched ones.
- A recorded manifest that no longer matches its receipt fails the replay; it
  never hands out a stale receipt.
- An operation that fails **after** the fence (stop timeout, a lease that
  never drained, a store error mid-copy, an uncertified exit) goes to
  `failed` and leaves the app fenced. That is deliberate: the source may have
  been stopped or half-read. To give the source back without continuing the
  move, run `outer admin app unfence --operation <uuid>` once the write-lease
  table is drained (see below), then confirm `migration_state = 'none'`.
  Re-running `admin app export` does **not** clear a failed fence: it resumes
  only while the operation is not terminal.
- The spool directory (`<data dir>/transfer/export-<pid>`) is removed on
  every exit path, success or failure.

### Rollback

Rollback means leaving the source serving: do **not** delete source data. The
source stays fenced until an operator aborts the operation, and every fenced
app answers 503 and is never woken (see the invariants), so an exported app is
offline until then.

- **A pure successful export (`exported`) that will not be imported** is
  aborted with `outer admin app rollback --operation <uuid>`. It moves the
  journal `exported -> rolled_back` through the normal one-step transition
  (taking over an expired owner; a live owner is refused), clears the marker
  with the same CAS and event as any fence clear, and the source serves
  again. It refuses any move-owned row (destination, import key or receipt)
  and directs it to `admin app move ... --rollback`; it also refuses
  `completed` (the source was moved) and any other phase. Retrying is safe
  and finishes a clear that crashed midway.
- **A failed operation** (`failed`/`rolled_back`, no live owner) is returned to
  service with `outer admin app unfence --operation <uuid>` (see below).
- `completed` never reopens the source. There is no automatic replay and no
  silent promotion back.

### Native recovery pin (`outer admin app pin-native`)

This is the operator-owned, last-resort **recovery evidence** for a certified
native source, not an artifact and not a rollback. It copies the fenced source
(cells, R2, KV, deploy objects with deploy/fleet values encrypted under
`OUTER_SECRET`, Git WAL bundles and a typed logical metadata snapshot) into a
dedicated operator namespace and records `pin:manifest` with the source and
destination identities, fence view, exact object digests/headers and an
explicit guarantee/exclusion list. The artifact (`noite-transfer-manifest-v1`)
is the importer's input; the pin is separate and never fed to Noite.

```sh
outer admin app pin-native [SLUG] --operation UUID [--receipt FILE]
```

Configuration is `OUTER_PIN_*` plus `OUTER_SECRET` from the move table. The
pin destination must be a distinct endpoint/bucket from the journal's artifact
reader and outside tenant/artifact prefixes. The operation must be live at
`stopped` or `exported`, owned by the app, with the certified Preserve stop,
the admission fence naming it, no admitted write leases, no deploy or prefix
cleanup in flight, and zero unsettled R2/D1/Git intents. A replay reads the
journaled locator, verifies every stored object and returns the same receipt;
a complete orphan manifest is validated and adopted. The command never
activates, unfences, rolls back or deletes, and makes no object-lock claim.

A forward move performs the same pin internally between export and the held
create. If that preparation fails before any destination attempt, the source
is still eligible for native `move --rollback`; the partial pin namespace is
resumable by the same operation and is never treated as a destination write.

### Known seam before a real move

The fence is checked by deploy admission, deploy builds hold a write lease,
and every serving wake (request, cron, always-on warm, deploy migrate step) is
refused while it is set. Git pushes, console settings, secret/domain writes
and preview lifecycle writers are not yet wired to `require_writable`/leases
(the journal slice's "later slice"). Until they are, the certificate relies on
the Preserve stop plus the deploy lease and the gated wakes; do not treat an
export as a point-in-time snapshot. The artifact says so itself
(`snapshot.atomic=false`, and the CLI prints the caveat). `admin app move`
inherits that non-atomic artifact and verifies the import receipt against it;
it does not turn the copy into a point-in-time snapshot.

## Inspect (read-only)

The container has no `sqlite3`; query from the host:

```sh
sqlite3 -readonly "file:/srv/outer/data/outer.sqlite?mode=ro" \
  "SELECT operation_id, app_id, slug, phase, fence_epoch, updated_at
     FROM app_migration ORDER BY created_at DESC LIMIT 20;"

sqlite3 -readonly "file:/srv/outer/data/outer.sqlite?mode=ro" \
  "SELECT id, slug, migration_state, migration_operation_id
     FROM app WHERE migration_state <> 'none';"

sqlite3 -readonly "file:/srv/outer/data/outer.sqlite?mode=ro" \
  "SELECT phase, at_ms, detail FROM app_migration_event
     WHERE operation_id = '<uuid>' ORDER BY id;"

sqlite3 -readonly "file:/srv/outer/data/outer.sqlite?mode=ro" \
  "SELECT app_id, COUNT(*) FROM app_write_lease
     WHERE expires_at > (strftime('%s','now') * 1000) GROUP BY app_id;"
```

## Manual recovery (only with an operation owner)

The export command resumes its own operation. For any other stuck operation,
an operator with the operation id can:

1. Inspect the phase and the last events; never guess a phase.
2. Take the operation over with the module's explicit CAS (`takeover` with the
   observed generation), then continue from the exact recorded phase.
3. Check `app_migration_effect` before repeating any external step.
4. For an abandoned operation, transition it to `failed` (or `rolled_back`
   only when the journal records no destination or import evidence). If a
   live process still holds the claim, it clears the fence itself; otherwise
   run `outer admin app unfence --operation <uuid>` and check the printed
   `"fenced": false`. The command refuses (with the reason) a live operation,
   a `completed` one, a marker owned by another operation, a still-live
   sibling operation, undrained leases, or any journal evidence that the
   destination may have written (a recorded destination, import key/receipt,
   activation attempted/recorded, `imported`/`activated`, or a destination
   write effect). It does not probe Noite for a waiver. Clearing the fence
   does not delete the journal; the row stays as the audit record.

Do not edit `app_migration` rows or `app.migration_state` by hand. The phase
trigger refuses illegal transitions, and a manual marker flip bypasses the
lease drain and the event log.

## Operator move and cutover (`outer admin app move SLUG`)

**Status: move + import + cutover slice.** This command drives one native app
through the journal to a hosted Noite destination. It still never deletes the
source; `completed` leaves the source fenced and retained. The destination
deployment is not performed by this command (see *Assumptions*).

```sh
outer admin app move SLUG [--operation UUID] [--expect-host HOST] [--resume|--rollback]
```

Configuration:

| Variable | Meaning |
|---|---|
| `OUTER_NOITE_API` / `OUTER_NOITE_GRANT_FILE` | The existing Noite client; the file holds only the bearer (mode 0600). Never read from argv or journaled. |
| `OUTER_NOITE_EDGE` | Noite's loopback edge origin. Required to verify the destination route; without it the cutover refuses instead of claiming success. |
| `OUTER_EXPORT_*` | The same artifact destination and credentials as `admin app export`. Request-only; never journaled or printed. |
| `OUTER_PIN_*` (`ENDPOINT`, `BUCKET`, `PREFIX`, `REGION`, `ACCESS_KEY_ID`, `SECRET_ACCESS_KEY`, `SESSION_TOKEN`) | The operator-owned native recovery pin destination. Required before a forward move can fence the source. Its endpoint/bucket must differ from the artifact reader; the prefix is never a separation boundary. Request-only. |
| `OUTER_SECRET` | Outer's existing at-rest AES-256-GCM key. The pin encrypts deploy/fleet secrets with it; a restore needs the same value. |
| `OUTER_MOVE_IMPORT_DEADLINE_SECS` | Bounded replay budget for one import (default 1800, 60–3300). |
| `OUTER_MOVE_ROUTE_DEADLINE_SECS` | Bounded edge/`/ready` verification window (default 90, 10–900). |

Flags: `--operation UUID` resumes one journal operation (default: the app's
live operation, else a new one; a completed move replays idempotently).
`--expect-host HOST` is the public host the destination must serve; it is
required on a fresh move (there is no safe default: the edge may carry the
Noite base, the Outer app host, or both) and is recorded in the journal. A
resume reads that host and refuses a conflicting value. Use the host Noite's
edge actually carries, for example `<slug>.noite.now` on the reference
install. `--rollback` returns the source to service instead of moving, but
only while no managed destination is recorded; otherwise it fails closed and
the source stays fenced.

### Flow

1. **Checkpoint validation and export.** The forward move first validates the
   operator pin destination: its prefix shape and, against the journal's
   artifact labels, that its endpoint/bucket are a distinct authority from the
   artifact reader. This happens **before** the source is fenced. It then runs
   the certified export unchanged (same code path as `admin app export`):
   fence, Preserve stop, drain, artifact, receipt. The source is 503 from the
   fence onward.
2. **Pin.** With the export receipt and certified stop recorded, the move
   copies the same certified source into the operator pin namespace and writes
   and reads back `pin:manifest`. It runs under the move's own live operation
   claim (the same owner/generation the journal already records), not a second
   claim, and never releases that claim early. The `pin:manifest` locator is
   the checkpoint: no held-project create runs until it is recorded for this
   operation.
3. **Destination.** Only after the pin exists, create the Noite project with
   the source slug already `held`, labelled `outer.owner`, `outer.app` and
   `outer.move=<operation>`. The create is idempotent on the operation id. A
   crash after create but before the id reaches the journal is recovered only
   by the exact `outer.move=<operation>` label, and only when its
   owner/app/slug still match. A same-owner/slug project without that exact
   label is never adopted; the move fails closed instead of adopting another
   project or creating a duplicate. The journal stores the destination id once
   and refuses any other.
4. **Import.** Commit write uncertainty in the journal, **then**
   `POST /v2/projects/{id}/transfer/import` with the exact stored receipt and
   the artifact credentials from `OUTER_EXPORT_*`. A failed uncertainty write
   aborts before any import is requested. The operation key is
   `outer-import-<operation uuid>`, written to the journal before the first
   POST and never changed. A 504, gateway error or transport timeout is
   replayed with the same key and body until Noite returns the stored receipt
   or the deadline expires. The receipt is checked for operation key,
   destination, source id/slug, fence, manifest digest/size, held state,
   installed object count, git (sha/refs), cells, D1 declarations and secret
   names. Only then is it journaled and the phase moved to `imported`.
5. **Cutover.** Persist write uncertainty in the journal, **then** activate
   the destination (`PUT .../state active`), persist the activation marker,
   flip Outer's row with the existing hosted fields (`platform=noite`,
   `noite_project_id=<id>`) and the hosted policy row, then verify Noite's
   `/ready` and the expected host through Noite's loopback edge. A failed
   uncertainty write aborts before activation is requested. Only a 2xx/3xx
   route and a 200 `/ready` complete the move. On any activation or
   verification failure the destination is set back to `held`, Outer's
   pointer is restored to native, and the source stays fenced; a resume
   retries the same operation.
6. **Completion.** `activated` then `completed`; the source remains fenced
   and its data remains. Deleting the source after the seven-day gate is out
   of this command's scope.

### Crash and resume

Every phase re-enters from `app_migration`:

- `started`/`fenced`/`stopped`/`exported` with no recorded destination:
  validate the pin configuration, rerun or replay the certified export,
  record/verify `pin:manifest` under the operation claim, then create or
  adopt only the exact `outer.move=<operation>` held project. Contract failures
  before any destination attempt leave the source eligible for native
  `move --rollback`.
- `exported`: use the stored certified receipt; if the pin locator is present,
  verify that same pin instead of copying again; otherwise produce it, then
  create/adopt the exact held project. Commit write uncertainty, then import
  once. A crash after the first import request leaves that uncertainty
  durable, so a later native rollback is refused.
- `imported`: use the stored import receipt (or replay the same import key if
  the crash was before the receipt was journaled), then mark write
  uncertainty, activate, persist the activation marker and verify. A crash
  between Outer's pointer flip and verification resumes here: a hosted row
  that already names this operation's destination is allowed and finishes the
  adoption, while any other hosted row is refused. A crash after the
  activation request leaves the uncertainty marker durable; a resume treats an
  already-`active` destination as activated, never as a fresh held project.
- `activated`: verify again and complete; a failed re-verification
  deactivates the destination and fails the operation. A later rollback is
  still refused because activation was durable.
- `completed`: print the stored report without touching Noite.

The destination id, expected host, import key and import receipt are journaled
facts; a resume cannot create a second destination, import into another one,
mint a second import key or activate twice.

### Rollback

There are two different states; do not conflate them.

**Pre-import rollback (no managed destination recorded).** If the journal has
no `dest_project_id`, no import key/receipt and no destination write effect,
`outer admin app move SLUG --rollback` may restore the source: it marks the
journal `rolled_back`, clears the admission fence and leaves the source data
untouched. This is the only case `move --rollback` allows. The export-only
`outer admin app rollback --operation UUID` similarly aborts a pure export;
it refuses any move-owned row (destination, import key or receipt) and points
at `admin app move ... --rollback`.

**Imported hold (any managed destination recorded).** Once the journal records
a destination — including a `held`, empty or never-deployed project — or any
import request/receipt, the destination may have been written. Data API grants
can write without a deploy, and reads do not serialize with writes, so an
empty deployment list or `held` is not proof of a read-only destination. The
native rollback is refused with a typed, actionable error; the destination is
neither deactivated nor deleted, Outer's row is not restored to native, and
the source stays fenced. The same fail-closed check applies to `failed` and
`rolled_back` legacy rows, and to `admin app unfence`.

Write uncertainty is committed before the first import request and again
before the activation request, so a lost import/activation response, timeout
or crash cannot make an imported or activated destination look like it was
never written.

**Recovery requires one of:**

1. a verified reverse movement: fence and certify the destination, export its
   current data and configuration, verify it, and import it back before the
   native source serves; or
2. a positive, durable, interlocked never-writable barrier proof issued by
   Noite for that exact destination and import operation.

Neither exists in this slice. **Reverse transfer is not implemented**, and
there is no Noite never-writable proof today, so an imported-hold source stays
fenced and its destination is retained. Do not use a network state/deployment
read as a substitute.

A **terminal import refusal** (`transfer_import_failed`, a destination that
is no longer held, a receipt/manifest mismatch, or the import deadline) is an
imported hold even when the journal phase is still `exported`: the import
request was made, so native rollback and unfence refuse. Clear or abandon the
artifact prefix with the usual store tools only after resolving that hold;
never reuse the operation key. Never hand-edit the failed journal row or
reuse its operation id/key.

Source data is never deleted. Noite availability is irrelevant to the guard:
the decision is made from durable journal facts, not a network observation.

### Assumptions and open contract points

- Noite main `ac7ced6d` provides create-with-initial-state, the transfer
  import/replay route, `GET`/`PUT .../state`, project labels and delete. No
  route-preview API exists, so the expected host is an operator input
  (`--expect-host`) and the route is probed directly against
  `OUTER_NOITE_EDGE` with that `Host`.
- Import leaves the destination `held` with no deployment; the importer
  requires the owner to re-set secret values and deploy before activation.
  That deployment/secrets step is **outside this command**. Until it runs,
  the edge route answers "not deployed", verification fails, and the
  destination is left held with the source fenced. Deploy externally, then
  rerun the same operation (it continues at `imported`). `held` suppresses
  serving, not writes: the deploy path and its D1 migrations are not gated by
  it, and data grants can write without a deploy. Once the journal records a
  destination or import request, the source is not eligible for a native
  rollback even if the project is still `held` and has no deployments.
- The audit trail prints the operation id, destination id, host, phases and
  counts only. Bearers and artifact credentials never appear in the journal,
  a receipt, the report or a log line.
