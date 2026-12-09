-- Phase 3 slice 1: per-app platform flag (stack spec §7 phase 3).
-- Existing rows default to 'native': zero behaviour change for unflagged apps.
-- 'noite' rows carry the hosted Noite project id they were provisioned as.

ALTER TABLE app ADD COLUMN platform TEXT NOT NULL DEFAULT 'native';
ALTER TABLE app ADD COLUMN noite_project_id TEXT;
