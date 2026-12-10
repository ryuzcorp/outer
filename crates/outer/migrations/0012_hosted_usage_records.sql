-- Hosted usage: per-attempt records and a resumable checkpoint (stack spec §4.7).
--
-- Noite's v2 /v2/usage adds a stable `recordId` to every record and a
-- `resumeCursor` (the last emitted row, final page included) to every page.
-- One terminal build is one record, and several builds share a minute, so the
-- natural key becomes (app, kind, window, record_id): summing values is then
-- the only correct build-minutes total. The v1 table keyed (app, kind, window)
-- collapsed distinct builds with MAX, so v1 `build_ms` rows can never be
-- billed exactly and are dropped; a fresh v2 replay repopulates them with
-- real per-attempt ids. Non-build rows survive with the v2 record id shape
-- (`kind:project:window`) so a replay updates instead of duplicating them.
--
-- `owner_id` is captured at apply time and `app_id` deliberately carries no
-- foreign key: deleting an app must not refund build minutes or request
-- counts already consumed in the accounting period. Rows age out by window.
-- Project → last known owner. Usage rows outlive the app, and a late record
-- for a project deleted between sweeps still has to be attributed; the
-- registry is written at provisioning/transfer and refreshed by each sweep.
-- Attribution is application-time, not event-time: Noite carries no
-- event-time owner, so a pre-transfer attempt delivered after the transfer is
-- charged to the owner at delivery. Close that upstream before enforcing
-- hosted quotas on transferred apps.
CREATE TABLE noite_project_owner (
  project_id TEXT PRIMARY KEY,
  app_id TEXT NOT NULL,
  owner_id TEXT NOT NULL,
  updated_at INTEGER NOT NULL
);
INSERT INTO noite_project_owner (project_id, app_id, owner_id, updated_at)
SELECT noite_project_id, id, owner_id, CAST(strftime('%s', 'now') AS INTEGER) * 1000
FROM app WHERE noite_project_id IS NOT NULL;

CREATE TABLE app_usage_record (
  app_id TEXT NOT NULL,
  owner_id TEXT NOT NULL,
  project_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  window TEXT NOT NULL,
  record_id TEXT NOT NULL,
  value INTEGER NOT NULL,
  -- `d1_bytes` carries the exact sample time; every other kind leaves it NULL.
  sampled_at TEXT,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (app_id, kind, window, record_id)
);

INSERT INTO app_usage_record
  (app_id, owner_id, project_id, kind, window, record_id, value, sampled_at, updated_at)
SELECT w.app_id, a.owner_id, w.project_id, w.kind, w.window,
       w.kind || ':' || w.project_id || ':' || w.window,
       w.value, NULL, w.updated_at
FROM app_usage_window AS w JOIN app AS a ON a.id = w.app_id
WHERE w.kind <> 'build_ms';

DROP TABLE app_usage_window;
CREATE INDEX app_usage_record_owner ON app_usage_record(owner_id, kind, window);

-- Feed capability. `feed_version` is the last observed page marker (absent
-- marker = v1). The old cursor is discarded so the first v2 sweep replays the
-- default window with per-attempt ids.
ALTER TABLE noite_usage_cursor ADD COLUMN feed_version INTEGER;
DELETE FROM noite_usage_cursor;

-- One row per applied page: the page and its checkpoint commit in the same
-- transaction, so a crash either replays the page or has the checkpoint.
CREATE TABLE noite_usage_page (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  cursor_from TEXT,
  cursor_to TEXT,
  first_window TEXT,
  last_window TEXT,
  records INTEGER NOT NULL,
  mapped INTEGER NOT NULL,
  unknown INTEGER NOT NULL,
  ambiguous INTEGER NOT NULL,
  feed_version INTEGER,
  applied_at INTEGER NOT NULL
);
CREATE INDEX noite_usage_page_applied ON noite_usage_page(applied_at);
