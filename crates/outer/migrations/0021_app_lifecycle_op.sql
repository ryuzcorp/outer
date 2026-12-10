-- App lifecycle admission for destructive native operations (stack spec §7).
--
-- A delete, rename or platform switch mutates prefixes and external state that
-- the migration journal may still need. `migration_state` alone cannot hold
-- that identity: it names a forward move and is deliberately not replaced by
-- an id that has no `app_migration` row. This migration adds the separate,
-- durable lifecycle identity those operations take before their first effect.
--
-- `app.lifecycle_operation_id` is the cross-process admission read. A
-- lifecycle row is created in the same immediate transaction that checks the
-- app's migration marker and journal; migration creation/fence and every
-- writer check the same column inside their own immediate transaction, so
-- whichever side commits first orders the other.
--
-- The row has no phase machine and no delete authorization time. It is a
-- suspended-operation identity: a crashed delete/rename/switch keeps its row
-- (and the app column) and only the exact same app + slug + kind (+ target)
-- may resume it. Completion deletes the row in the same transaction as the
-- terminal app effect. Rows are never expired by a TTL.
--
-- Retained and uncertain apps fail closed in this slice: a completed source
-- and any open incident refuse destructive purge/rename/switch. Source-
-- retention finalization (every app moved and verified, seven quiet days after
-- the last move or incident, and the ingress handoff) is phase-4 gating work
-- and has no table or manual waiver here.

ALTER TABLE app ADD COLUMN lifecycle_operation_id TEXT;

CREATE TABLE app_lifecycle_op (
  operation_id TEXT PRIMARY KEY,
  app_id TEXT NOT NULL REFERENCES app (id) ON DELETE CASCADE,
  kind TEXT NOT NULL CHECK (kind IN ('purge', 'rename', 'switch')),
  slug TEXT NOT NULL,
  -- app_id, slug, kind and target, joined with a unit separator. This is the
  -- exact resume key; a retry with another slug or target is a conflict, not
  -- an adoption.
  source_key TEXT NOT NULL,
  target_slug TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

-- At most one suspended lifecycle operation per app, and one app per
-- operation. A stale retry cannot attach to another owner's row.
CREATE UNIQUE INDEX app_lifecycle_op_app ON app_lifecycle_op(app_id);
CREATE UNIQUE INDEX app_lifecycle_owner ON app(lifecycle_operation_id)
  WHERE lifecycle_operation_id IS NOT NULL;
