# App migration journal and fence (stack spec §7 phase 4)

**Status: primitives only.** This is the durable state a per-app move will
use. There is no `outer admin migrate-app` command, no route, no MCP tool, no
proxy or fleet-stop change, and no export/import/cutover code yet. Nothing
here runs unless an operator creates a journal row, and every new table starts
empty.

Migration `0014_app_migration_journal.sql` adds:

| Object | Purpose |
|---|---|
| `app_migration` | One row per operation: `operation_id` (UUID), app/slug, destination platform and project id/labels, phase, source/fence epochs, manifest digest, actor uid/host, owner lease fields, timestamps. No secrets, env values, ciphertext, object bodies or presigned URLs. |
| `app_migration_event` | Append-only phase log with a timestamp and a short detail. |
| `app_migration_effect` | Idempotent external-effect log keyed by `(operation_id, effect_key)`. A resumed operation checks this key instead of repeating a completed effect. |
| `app_write_lease` | Admission leases a writer holds until its final write. The fence drains by waiting for non-expired leases. |
| `app.migration_state` | The durable admission marker: `none`, `migrating`, `complete` or `failed`. |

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

There is no operator command yet. If a future server-side operation crashes
and is not resumed automatically, an operator with the operation id can:

1. Inspect the phase and the last events; never guess a phase.
2. Take the operation over with the module's explicit CAS (`takeover` with the
   observed generation), then continue from the exact recorded phase.
3. Check `app_migration_effect` before repeating any external step.
4. For an abandoned operation, transition to `failed` (or `rolled_back` before
   activation) and then clear the fence. Clearing the fence does not delete
   the journal; the row stays as the audit record.

Do not edit `app_migration` rows or `app.migration_state` by hand. The phase
trigger refuses illegal transitions, and a manual marker flip bypasses the
lease drain and the event log.
