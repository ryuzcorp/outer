-- Open signup retired invite codes and the waitlist (#207); nothing reads or
-- writes these since. The owner approved deleting the data (2026-12-01); the
-- release's pre-release state copy keeps the last snapshot with them.

DROP INDEX IF EXISTS invite_code_createdBy;
DROP TABLE IF EXISTS invite_code;
DROP TABLE IF EXISTS waitlist;
ALTER TABLE verification DROP COLUMN inviteCode;
