-- Operator cutover state for `outer admin app move` (stack spec §7 phase 4).
--
-- The journal from 0014 and the export receipt from 0015 remain the only
-- state machine. This migration adds the destination-side facts the cutover
-- must remember so a crash resumes instead of repeating an external effect:
--
-- - the destination project id (already present as `dest_project_id`, now set
--   once from the actual create response) and whether this operation created
--   it. An adopted held project is never deleted by a rollback;
-- - the expected public host the edge verification probes, so a resume does
--   not need to be told again;
-- - the exact import receipt and the operation key it was imported under.
--   The key is derived from the operation id and stored so a resume can prove
--   it never mints a second import identity.
--
-- No credential, import source key, bearer or artifact body is stored here.

-- The exact `ImportReceipt` JSON returned by Noite's detached import.
ALTER TABLE app_migration ADD COLUMN import_receipt_json TEXT;
-- The stable import operation key (`outer-import-<operation uuid>`); set once.
ALTER TABLE app_migration ADD COLUMN import_operation_key TEXT;
-- The host the destination must serve on, probed through Noite's edge.
ALTER TABLE app_migration ADD COLUMN move_host TEXT;
-- 1 when this operation's create produced the destination. 0 for a project
-- adopted from a previous attempt; rollback never deletes those.
ALTER TABLE app_migration ADD COLUMN dest_created INTEGER NOT NULL DEFAULT 0
  CHECK (dest_created IN (0, 1));
