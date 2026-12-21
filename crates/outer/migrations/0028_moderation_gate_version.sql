-- Version Jev's cached verdicts (moderation-gate batch).
--
-- `moderation_text` and `moderation_global` were keyed by the bare text
-- hash, so a `clear` verdict classified under one model would clear the
-- same text under the next. `gate_version` records which classifier
-- configuration (model id plus prompt/threshold versions, see
-- gate::gate_version) produced the verdict: a `clear` row counts only when
-- it matches the current version, and every pre-migration row ('')
-- re-classifies once — which is wanted, because they were cleared before
-- the packed-block reopen floors. The admin's `allowed` rows ignore the
-- version, so a human override survives every model bump.

ALTER TABLE moderation_text ADD COLUMN gate_version TEXT NOT NULL DEFAULT '';
ALTER TABLE moderation_global ADD COLUMN gate_version TEXT NOT NULL DEFAULT '';
