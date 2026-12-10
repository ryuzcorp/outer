-- Phase 3 edge/lifecycle policy (stack spec §4.5, §4.6, §7 phase 3).
--
-- One row per hosted app. `generation` advances in the same local
-- transaction as every policy input (plan, visibility, moderation,
-- expiry, desired state, custom-domain claim); the Noite reconcile commits
-- `ready_generation = generation` last, after the edge-visible state,
-- limits, labels and domain set are applied. `generation != ready_generation`
-- is the one pending predicate: the edge and the proxy refuse in that window,
-- so a restricted app never stays public while Noite is slow or unreachable.
--
-- Existing hosted rows start ready: their local policy already matched the
-- provisioned Noite project, so only the tenant host is authorized until
-- the first reconcile records its active custom hosts.
CREATE TABLE app_hosted_policy (
  app_id TEXT PRIMARY KEY REFERENCES app(id) ON DELETE CASCADE,
  generation INTEGER NOT NULL DEFAULT 1,
  ready_generation INTEGER NOT NULL DEFAULT 1,
  -- The indexing policy Noite had when ready_generation was committed. The
  -- edge denies while it differs from the local visibility's policy, so a
  -- downgrade's `noindex` takes effect before Noite's route table catches up.
  applied_index TEXT,
  -- A one-way intent from a plan downgrade/ownership transfer over the new
  -- owner's app cap: remove every hosted custom-domain claim.
  demote_domains INTEGER NOT NULL DEFAULT 0,
  last_attempt_at INTEGER,
  last_error TEXT,
  updated_at INTEGER NOT NULL
);

INSERT INTO app_hosted_policy
  (app_id, generation, ready_generation, applied_index, demote_domains, updated_at)
SELECT a.id, 1, 1,
       CASE a.visibility WHEN 'public' THEN 'index' ELSE 'noindex' END,
       0, CAST(strftime('%s', 'now') AS INTEGER) * 1000
FROM app AS a WHERE a.platform = 'noite';

-- Verified custom hosts observed at one fully applied generation. The edge
-- authorizes a custom hostname only when its row's generation is the app's
-- current `ready_generation`; tenant and flat preview hosts are derived from
-- the slug and the configured bases instead.
CREATE TABLE app_hosted_domain (
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  hostname TEXT NOT NULL,
  generation INTEGER NOT NULL,
  PRIMARY KEY (app_id, hostname)
);

-- Noite usage feed (stack spec §4.7): one sweep owner, a durable cursor and
-- deduped windows. Records are at-least-once and storage gauges re-emit for
-- the current hour, so the natural key is (app, kind, window), never an
-- increment. Counter kinds keep the larger value; gauges keep the latest.
CREATE TABLE noite_usage_cursor (
  id TEXT PRIMARY KEY,
  cursor TEXT,
  updated_at INTEGER NOT NULL
);

CREATE TABLE app_usage_window (
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  project_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  window TEXT NOT NULL,
  value INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (app_id, kind, window)
);
CREATE INDEX app_usage_window_project ON app_usage_window(project_id, kind, window);
