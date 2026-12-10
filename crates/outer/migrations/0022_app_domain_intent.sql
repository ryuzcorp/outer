-- Durable per-domain Cloudflare custom-hostname intents (stack spec §7).
--
-- A native custom-domain add/remove issues a Cloudflare for SaaS mutation
-- whose acknowledgement can be lost to a client disconnect, a timed-out
-- request, a killed server or a restart. A stopped fleet cannot settle a
-- request Outer already sent, and a GET/list of the hostname is not a
-- request-unique acknowledgement. The intent row is armed in the same
-- immediate transaction that re-reads `app.migration_state` and
-- `app.lifecycle_operation_id`, immediately before the first authoritative
-- Cloudflare call, and is deleted only in the same immediate transaction
-- that completes the exact `app_domain` insert/delete after the remote
-- acknowledgement. Every other outcome leaves the row armed.
--
-- There is deliberately no TTL, force-forget or reread unlock. An armed row
-- is a hard export block through `apps::data_intent::unsettled`, the same
-- single certification aggregate used for R2/D1/Git intents.
--
-- A destructive purge (`remove_all_for_app`) arms one row per stored
-- hostname under the app's own admitted lifecycle operation, so a partially
-- removed set resumes under the same operation. The `(app_id, hostname)`
-- key allows those batch rows to coexist; single domain operations still
-- refuse a second intent for the same app in their arm transaction.
--
-- The row carries only the public hostname and Cloudflare hostname id:
-- no token, DNS value, certificate or object body.

CREATE TABLE app_domain_intent (
  intent_id TEXT PRIMARY KEY,
  app_id TEXT NOT NULL REFERENCES app (id) ON DELETE RESTRICT,
  operation TEXT NOT NULL CHECK (operation IN ('add', 'remove')),
  hostname TEXT NOT NULL,
  -- The exact Cloudflare custom-hostname id a remove must delete; NULL for
  -- an add, where the id is learned from the create acknowledgement (or an
  -- exact resume's lookup).
  cf_custom_hostname_id TEXT,
  armed_at INTEGER NOT NULL,
  CHECK ((operation = 'add' AND cf_custom_hostname_id IS NULL)
      OR (operation = 'remove' AND cf_custom_hostname_id IS NOT NULL))
);

-- One intent per stored hostname. A normal add/remove additionally checks
-- that no other hostname intent exists for the app in its arm transaction.
CREATE UNIQUE INDEX app_domain_intent_app_hostname
  ON app_domain_intent(app_id, hostname);
