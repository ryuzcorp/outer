-- Durable per-app console R2 mutation intents (stack spec §7 phase 4).
--
-- The console R2 panel shells out to `cello r2 put` / `cello r2 delete`
-- against the app's own bucket prefix. Stopping the fleet does not settle a
-- request the console admitted earlier: a lost acknowledgement, timeout,
-- killed process or server restart can still let that remote write settle
-- after an export certified the source snapshot.
--
-- This table is the restart-durable half of the drain contract. One
-- create-only row is armed in the same immediate transaction that re-reads
-- `app.migration_state`, immediately before the `cello r2` child starts, and
-- it is deleted only on a definitive positive acknowledgement or a spawn
-- failure that proves nothing was sent. A timeout, signal, non-zero exit,
-- cancellation, lost response or restart leaves it armed on purpose: the
-- remote outcome is unknown and no time delay, re-read or process death
-- disproves an accepted write.
--
-- `set_fence` flips `app.migration_state` in its own immediate transaction
-- and `arm` refuses unless the marker is exactly `none`, so whichever commits
-- first orders the other: a fence committed first denies the arm, and an arm
-- committed first is visible to the export's zero-intent certification read.
-- No transaction is held across the remote call.
--
-- No key, bucket, object body, credential or destination is stored here; the
-- export only needs an operator-safe count.

CREATE TABLE app_data_intent (
  intent_id TEXT PRIMARY KEY,
  app_id TEXT NOT NULL REFERENCES app (id) ON DELETE CASCADE,
  operation TEXT NOT NULL CHECK (operation IN ('put', 'delete')),
  armed_at INTEGER NOT NULL
);

CREATE INDEX app_data_intent_app ON app_data_intent(app_id);
