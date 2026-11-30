-- Browser telemetry (F2): per-issue source and the per-app opt-out.
--
-- error_issue.source marks browser-captured issues; every existing row is
-- server-side. app.browser_telemetry gates the c.js injection and the /_outer/b
-- beacon (1 = on, 0 = off, no injection, beacon 204s and drops).

ALTER TABLE error_issue ADD COLUMN source TEXT NOT NULL DEFAULT 'server' CHECK (source IN ('server', 'browser'));
ALTER TABLE app ADD COLUMN browser_telemetry INTEGER NOT NULL DEFAULT 1 CHECK (browser_telemetry IN (0, 1));
