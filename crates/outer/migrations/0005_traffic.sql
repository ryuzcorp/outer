-- Script-free visitor analytics (F1): per-day per-dimension pageview and
-- visitor counts, aggregated in memory by observe::metrics and flushed on
-- the same cadence as metric_minute/path_hour/visitor_day.
--
-- day uses the same UTC-day encoding as visitor_day
-- (unix_ms.div_euclid(86_400_000)). visitors is an absolute distinct count
-- per (app, day, dim, key), upserted with max() so a restart mid-day (which
-- resets the in-memory salted sets) never rewinds the row; pageviews ships
-- additive deltas. dim='total', key='' holds the app's daily totals.

CREATE TABLE traffic_day (
  app_id TEXT NOT NULL REFERENCES app (id) ON DELETE CASCADE,
  day INTEGER NOT NULL,
  dim TEXT NOT NULL CHECK (dim IN ('total', 'page', 'referrer', 'utm_source', 'country', 'device', 'browser')),
  key TEXT NOT NULL,
  pageviews INTEGER NOT NULL DEFAULT 0,
  visitors INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (app_id, day, dim, key)
);
