-- Operator export certification (stack spec §7 phase 4, native source).
--
-- The durable journal from 0014 remains the only migration state machine.
-- This migration adds the columns one native export needs:
--
-- - the artifact receipt (manifest size + the exact `ExportReceipt` JSON a
--   Noite importer consumes) so a replayed export returns the certified
--   result instead of copying twice;
-- - the fleet Preserve-stop request/result. The CLI owner writes
--   `stop_requested_at`; the serving process (the only owner of the fleet
--   child) writes `stop_exit_code`/`stop_detail`/`stop_completed_at`. Those
--   columns are a request/result ledger, not a second phase machine: the
--   operation phase still moves only through `app_migration`.
--
-- No secret value, ciphertext, object body or presigned URL is stored. The
-- receipt carries identifiers, counts and hashes only.

ALTER TABLE app_migration ADD COLUMN manifest_size INTEGER;
-- Bounded `ExportReceipt` JSON; the receipt never carries a credential.
ALTER TABLE app_migration ADD COLUMN receipt_json TEXT;
-- When the operator's export asked for a certified source stop.
ALTER TABLE app_migration ADD COLUMN stop_requested_at INTEGER;
-- The source child's exit code, written by the serving process. 0 is the
-- only value that certifies (`--require-drain-proof`); 4 is a Handoff.
ALTER TABLE app_migration ADD COLUMN stop_exit_code INTEGER;
-- A short operator-safe stop story (never a log line, body or credential).
ALTER TABLE app_migration ADD COLUMN stop_detail TEXT;
ALTER TABLE app_migration ADD COLUMN stop_completed_at INTEGER;

CREATE INDEX app_migration_pending_stop ON app_migration(stop_requested_at)
  WHERE stop_requested_at IS NOT NULL AND stop_completed_at IS NULL;
