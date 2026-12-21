-- Cross-app Jev verdict cache (moderation-cost batch).
--
-- `moderation_text` is per app, so the same boilerplate string is
-- re-classified (and re-billed) once per app that carries it: 81% of one
-- prod app's cached chunks already existed in another app's rows. Jev's own
-- verdict for identical normalized text cannot differ between apps, so a
-- `clear` verdict is shared globally here. `allowed` (a human admin's
-- per-app decision) is never shared: one app's allow must not clear text
-- in another app. Blocked and queued chunks are still never recorded, so
-- the next deploy re-checks them.
--
-- Both this table and `moderation_text` are capped by row count (oldest
-- `checked_at` first). Eviction only costs a re-classification later: it
-- can never let unreviewed text through, because a cache miss classifies.

CREATE TABLE moderation_global (
  text_hash TEXT NOT NULL PRIMARY KEY,
  verdict TEXT NOT NULL CHECK (verdict IN ('clear')),
  checked_at INTEGER NOT NULL
);
