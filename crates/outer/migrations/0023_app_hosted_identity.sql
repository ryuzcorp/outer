-- no-transaction
--
-- New hosted apps have no Outer execution identity (stack spec §4, §6).
--
-- `app.uid`, `app.port` and `app.internal_port` are the native fleet's
-- execution identity: a Unix uid in OUTER_APP_UID_RANGE and two loopback
-- ports. A `platform = 'noite'` row created now runs entirely on Noite and
-- never uses them, yet the old `uid INTEGER NOT NULL` made every hosted
-- create take a slot from the 1,024-uid native range, so the whole product
-- hit `Capacity { resource: "uids" }` at the 1,025th app (G11 in the native
-- deletion map).
--
-- Relax `uid` to nullable (its UNIQUE index keeps native uids unique;
-- SQLite allows many NULLs in a UNIQUE column) so the hosted create can
-- insert a row with no identity. Every existing row is copied unchanged:
-- hosted rows from before this migration, including a native source an
-- in-flight move adopted on Noite, keep the uid and ports they were created
-- with. A rollback can still restore that identity, and the freed-range
-- accounting is the create paths' (native rows allocate, hosted creates
-- insert NULL), never a backfill.
--
-- SQLite cannot drop a NOT NULL constraint in place, so this is the one
-- table rebuild in this repo's migration history. It follows
-- https://sqlite.org/lang_altertable.html#otheralter:
--   - foreign_keys OFF (outside the transaction, where the pragma takes
--     effect) so DROP TABLE app does not run the implicit delete that would
--     cascade through every child table's `REFERENCES app ... CASCADE`;
--   - one immediate transaction for create/copy/drop/rename;
--   - every column, default and CHECK the table had after 0022, in the same
--     order (INSERT ... SELECT * depends on it), with only `uid` relaxed;
--   - both indexes recreated (they are dropped with the old table).
-- `-- no-transaction` is required for the foreign_keys pragma; the explicit
-- BEGIN/COMMIT keeps the rebuild atomic, and a failure rolls the whole
-- transaction back and leaves the connection's foreign_keys restored below.
--
-- Eligibility (a native row has a uid; only a hosted create inserts NULL)
-- is not a CHECK constraint: the phase-4 mover flips a live native row to
-- `noite` while it keeps its identity until rollback can no longer select
-- it, so the invariant is enforced by the create paths, not the schema.
-- Once native rows are gone (§7 phase 4) the columns can be dropped in one
-- additive migration.

PRAGMA foreign_keys = OFF;
PRAGMA legacy_alter_table = ON;
BEGIN IMMEDIATE;

CREATE TABLE app_new (
  id TEXT PRIMARY KEY,
  slug TEXT NOT NULL UNIQUE,
  owner_id TEXT NOT NULL REFERENCES user (id),
  name TEXT,
  uid INTEGER UNIQUE,
  port INTEGER UNIQUE,
  internal_port INTEGER UNIQUE,
  desired_state TEXT NOT NULL DEFAULT 'running' CHECK (desired_state IN ('running', 'stopped')),
  asleep_since INTEGER,
  last_request_at INTEGER,
  last_deploy_sha TEXT,
  visibility TEXT NOT NULL DEFAULT 'unlisted' CHECK (visibility IN ('unlisted', 'public')),
  moderation_state TEXT NOT NULL DEFAULT 'ok' CHECK (moderation_state IN ('ok', 'held', 'suspended')),
  paused_reason TEXT,
  last_activity_at INTEGER NOT NULL,
  inactivity_notices INTEGER NOT NULL DEFAULT 0,
  expired_at INTEGER,
  created_at INTEGER NOT NULL,
  always_on INTEGER NOT NULL DEFAULT 0 CHECK (always_on IN (0, 1)),
  preview_sha TEXT,
  preview_updated_at INTEGER,
  preview_port INTEGER,
  preview_internal_port INTEGER,
  downgraded_stopped_at INTEGER,
  downgrade_purge_warned_at INTEGER,
  storage_frozen_at INTEGER,
  storage_frozen_detail TEXT,
  r2_measured_bytes INTEGER,
  last_crawl_at INTEGER,
  access_mode TEXT NOT NULL DEFAULT 'open',
  access_hash TEXT,
  access_version INTEGER NOT NULL DEFAULT 0,
  adults_only INTEGER NOT NULL DEFAULT 0 CHECK (adults_only IN (0, 1)),
  notify_owner INTEGER NOT NULL DEFAULT 1,
  notify_token_gen INTEGER NOT NULL DEFAULT 0,
  browser_telemetry INTEGER NOT NULL DEFAULT 1 CHECK (browser_telemetry IN (0, 1)),
  platform TEXT NOT NULL DEFAULT 'native',
  noite_project_id TEXT,
  migration_state TEXT NOT NULL DEFAULT 'none'
  CHECK (migration_state IN ('none', 'migrating', 'complete', 'failed')),
  migration_operation_id TEXT,
  lifecycle_operation_id TEXT
);

INSERT INTO app_new SELECT * FROM app;

DROP TABLE app;
ALTER TABLE app_new RENAME TO app;

CREATE INDEX app_owner ON app (owner_id);
CREATE UNIQUE INDEX app_lifecycle_owner ON app (lifecycle_operation_id)
  WHERE lifecycle_operation_id IS NOT NULL;

COMMIT;
PRAGMA legacy_alter_table = OFF;
PRAGMA foreign_keys = ON;
