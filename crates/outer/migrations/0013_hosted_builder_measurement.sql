-- Hosted build metering: the measured builder-stage time (stack spec §4.7).
--
-- Noite `feedVersion: 3` adds an optional `builderMs` to each terminal
-- `build_ms` attempt: the persisted schema-303 `build_stage_ms` (tenant CI
-- workflow, package install and build command). It is a measurement, unlike
-- the attempt's `value`, which stays admission-to-terminal wall clock. NULL
-- means unknown (pre-build reject, crashed run, or a row written before the
-- measurement existed); a measured sub-millisecond stage is a real `0`.
--
-- The column is additive and nullable: `value`, `record_id`, `window` and
-- ownership keep their v2 meaning, and build-minutes admission still uses
-- native install+build time only. The first stored measurement is immutable;
-- a replay may fill an unknown value but never overwrite one.
ALTER TABLE app_usage_record ADD COLUMN builder_ms INTEGER;

-- An older Outer already persisted `feedVersion: 3` (it only checked >= 2)
-- while never reading `builderMs`. Reset ONLY the capability marker so the
-- new consumer's first v3 page replays once from Noite's default bounded
-- lookback (24 h); the cursor and every record stay untouched. A NULL marker
-- (pre-v2) is left alone and takes the existing v2 replay.
UPDATE noite_usage_cursor SET feed_version = 2 WHERE feed_version >= 3;
