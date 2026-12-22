-- Mail opt-out scopes (billing, collaboration, ops) plus the email-hash
-- opt-out table for recipients without an account (collaborator invites to
-- addresses that never signed up). A pre-account opt-out keeps suppressing
-- after the address creates an account: send-time checks consult both the
-- `alert_prefs` row and this table.
ALTER TABLE alert_prefs ADD COLUMN billing INTEGER NOT NULL DEFAULT 1;
ALTER TABLE alert_prefs ADD COLUMN collaboration INTEGER NOT NULL DEFAULT 1;
ALTER TABLE alert_prefs ADD COLUMN ops INTEGER NOT NULL DEFAULT 1;
ALTER TABLE alert_prefs ADD COLUMN moderation INTEGER NOT NULL DEFAULT 1;
ALTER TABLE alert_prefs ADD COLUMN app_messages INTEGER NOT NULL DEFAULT 1;

CREATE TABLE email_optout (
  email_hash TEXT NOT NULL,
  scope TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (email_hash, scope)
);
