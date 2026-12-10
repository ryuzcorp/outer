-- Durable per-app native Git publication intents (stack spec §7 phase 4).
--
-- A native commit, preview publish, promote, preview clear or repo init can
-- issue an authoritative manifest PUT. A client disconnect, a killed server
-- or a lost acknowledgement can leave that PUT settling after the request is
-- gone; a stopped fleet and the write lease do not settle a request that was
-- already admitted. This table arms one row immediately before the first
-- authoritative Git mutation and deletes it only on a direct PUT success or
-- a proven no-effect outcome (no request issued and local refs verified
-- restored).
--
-- An armed row is a hard cutover block: a later manifest read, list, TTL or
-- process death cannot prove the PUT did not/will not apply, so export
-- certification counts these rows alongside `app_data_intent` and refuses
-- while any remain. There is deliberately no force-forget path.
--
-- `arm_git` re-reads `app.migration_state` in the same immediate transaction
-- that inserts the row, exactly like `app_data_intent`: a fence committed
-- first refuses the arm before any mutation, and an armed row committed first
-- is visible to the export's zero-certification read.
--
-- No object body, destination, credential or commit message is stored; the
-- slug/operation are safe audit labels and the export only needs a count.

CREATE TABLE app_git_intent (
  intent_id TEXT PRIMARY KEY,
  app_id TEXT NOT NULL REFERENCES app (id) ON DELETE CASCADE,
  operation TEXT NOT NULL CHECK (operation IN (
    'publish_main',
    'publish_preview',
    'promote_preview',
    'clear_preview',
    'init_repo'
  )),
  slug TEXT NOT NULL,
  armed_at INTEGER NOT NULL
);

CREATE INDEX app_git_intent_app ON app_git_intent(app_id);
