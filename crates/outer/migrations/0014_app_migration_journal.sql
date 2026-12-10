-- Migration journal for moving one app between platforms (stack spec §7 phase 4).
--
-- One row per `outer admin migrate-app` operation, an append-only event log,
-- an idempotent effect log keyed by (operation, key), and the durable per-app
-- admission marker. This migration changes no behavior by itself: every new
-- table starts empty and `app.migration_state` defaults to `none`.
--
-- The journal deliberately carries no foreign key to `app`: a terminal row is
-- the audit record and outlives any later source purge. It also has no column
-- for secrets, env values, ciphertext, object bodies or presigned URLs. The
-- effect log stores only an opaque key and a short detail supplied by the
-- server, never object contents.

-- The admission marker every writer surface consults. `migrating` means a
-- migration fence is set and new mutations must be refused; `complete` and
-- `failed` keep the source fenced until an operator clears it. The journal row
-- is the source of truth; this column is the cheap cross-process read.
ALTER TABLE app ADD COLUMN migration_state TEXT NOT NULL DEFAULT 'none'
  CHECK (migration_state IN ('none', 'migrating', 'complete', 'failed'));
-- The operation that set the current marker. Clearing the fence CASes on this
-- id, so a retried clear from an older operation cannot reopen an app whose
-- fence now belongs to a newer one.
ALTER TABLE app ADD COLUMN migration_operation_id TEXT;

CREATE TABLE app_migration (
  operation_id TEXT PRIMARY KEY,
  app_id TEXT NOT NULL,
  slug TEXT NOT NULL,
  -- Destination platform and project identity. Address the destination by id,
  -- never by slug alone; labels are the verified `outer.owner`/`outer.app`
  -- snapshot used at import time.
  destination TEXT NOT NULL,
  dest_project_id TEXT,
  dest_labels TEXT NOT NULL DEFAULT '{}',
  -- Active phases progress forward one step at a time; the three terminal
  -- phases never leave this column again.
  phase TEXT NOT NULL CHECK (phase IN (
    'started', 'fenced', 'stopped', 'exported', 'imported', 'activated',
    'completed', 'rolled_back', 'failed'
  )),
  source_epoch INTEGER,
  -- Monotonic per app across operations (`MAX(fence_epoch)+1` at fence time).
  fence_epoch INTEGER,
  manifest_digest TEXT,
  destination_activated_at INTEGER,
  -- Who started the operation, from the operator socket peer, never the body.
  actor_uid INTEGER NOT NULL,
  actor_host TEXT NOT NULL,
  last_error TEXT,
  -- Operation-scoped lease: only the owning server instance and generation may
  -- transition this row. A stale owner is taken over only by explicit CAS.
  owner_instance_id TEXT,
  owner_generation INTEGER NOT NULL DEFAULT 0,
  owner_heartbeat_at INTEGER,
  owner_expires_at INTEGER,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

-- At most one nonterminal operation per app, enforced by the database.
CREATE UNIQUE INDEX app_migration_one_live ON app_migration(app_id)
  WHERE phase NOT IN ('completed', 'rolled_back', 'failed');
CREATE INDEX app_migration_app_created ON app_migration(app_id, created_at);

-- Phase transitions are a database invariant, not only a Rust one: a future
-- caller cannot skip `fenced` -> `activated`, and cannot leave a terminal row.
CREATE TRIGGER app_migration_transition_guard
BEFORE UPDATE OF phase ON app_migration
WHEN NEW.phase <> OLD.phase AND NOT (
  (OLD.phase = 'started'   AND NEW.phase IN ('fenced', 'rolled_back', 'failed')) OR
  (OLD.phase = 'fenced'    AND NEW.phase IN ('stopped', 'rolled_back', 'failed')) OR
  (OLD.phase = 'stopped'   AND NEW.phase IN ('exported', 'rolled_back', 'failed')) OR
  (OLD.phase = 'exported'  AND NEW.phase IN ('imported', 'rolled_back', 'failed')) OR
  (OLD.phase = 'imported'  AND NEW.phase IN ('activated', 'rolled_back', 'failed')) OR
  (OLD.phase = 'activated' AND NEW.phase IN ('completed', 'rolled_back', 'failed'))
)
BEGIN
  SELECT RAISE(ABORT, 'invalid app_migration phase transition');
END;

-- Identity is frozen: an operation id, app, actor and creation time never move.
CREATE TRIGGER app_migration_identity_immutable
BEFORE UPDATE OF operation_id, app_id, actor_uid, actor_host, created_at
ON app_migration
BEGIN
  SELECT RAISE(ABORT, 'app_migration identity is immutable');
END;

-- The journal is an audit record: it is never deleted.
CREATE TRIGGER app_migration_no_delete
BEFORE DELETE ON app_migration
BEGIN
  SELECT RAISE(ABORT, 'app_migration rows are append-only');
END;

CREATE TABLE app_migration_event (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  operation_id TEXT NOT NULL REFERENCES app_migration (operation_id),
  phase TEXT NOT NULL,
  at_ms INTEGER NOT NULL,
  -- Short operator/server detail; never secrets or object bodies.
  detail TEXT
);
CREATE INDEX app_migration_event_operation ON app_migration_event(operation_id);

CREATE TRIGGER app_migration_event_append_only_update
BEFORE UPDATE ON app_migration_event
BEGIN
  SELECT RAISE(ABORT, 'app_migration_event is append-only');
END;
CREATE TRIGGER app_migration_event_append_only_delete
BEFORE DELETE ON app_migration_event
BEGIN
  SELECT RAISE(ABORT, 'app_migration_event is append-only');
END;

-- External effects (a staged object, a destination import, a domain adoption)
-- are recorded by an opaque key and only once per operation. A resumed
-- operation checks this log before repeating an effect.
CREATE TABLE app_migration_effect (
  operation_id TEXT NOT NULL REFERENCES app_migration (operation_id),
  effect_key TEXT NOT NULL,
  recorded_at INTEGER NOT NULL,
  detail TEXT,
  PRIMARY KEY (operation_id, effect_key)
) WITHOUT ROWID;

CREATE TRIGGER app_migration_effect_append_only_update
BEFORE UPDATE ON app_migration_effect
BEGIN
  SELECT RAISE(ABORT, 'app_migration_effect is append-only');
END;
CREATE TRIGGER app_migration_effect_append_only_delete
BEFORE DELETE ON app_migration_effect
BEGIN
  SELECT RAISE(ABORT, 'app_migration_effect is append-only');
END;

-- Admission leases. A writer takes a lease in the same statement that reads
-- the admission marker, so a fence committed first denies the insert instead
-- of racing it. The fence drains by waiting for non-expired leases to vanish.
CREATE TABLE app_write_lease (
  id TEXT PRIMARY KEY,
  app_id TEXT NOT NULL,
  -- Set when the lease belongs to the migration operation itself.
  operation_id TEXT,
  instance_id TEXT NOT NULL,
  purpose TEXT NOT NULL,
  acquired_at INTEGER NOT NULL,
  heartbeat_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL
);
CREATE INDEX app_write_lease_app ON app_write_lease(app_id, expires_at);
CREATE INDEX app_write_lease_expiry ON app_write_lease(expires_at);
