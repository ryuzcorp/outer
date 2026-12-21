-- Per-email OTP wrong-code lockout (auth-abuse L-??).
--
-- The `verification` row burns after 5 wrong guesses per code, but a resend
-- mints a fresh row and resets that counter, so guessing across resends was
-- unbounded (modulo the 5/h/email + 30/h/IP send/verify caps). This table
-- holds the lockout that survives resends: after 10 compared wrong codes
-- within 1 h for one canonical email (`rate_limit_events` action
-- `otp_wrong`), both verify and send refuse that email until
-- `locked_until_ms`. A repeat lockout within 24 h of the previous one
-- doubles the duration (15 min base), capped at 4 h. A successful sign-in
-- deletes the row outright, and the daily prune drops rows whose lockout
-- ended over 24 h ago (past any escalation memory).
--
-- Keys are `canonical_email_for_limits` output (plus-folded, Gmail
-- de-dotted), never the stored account identity.

CREATE TABLE otp_email_lockout (
  email TEXT PRIMARY KEY,
  locked_until_ms INTEGER NOT NULL,
  duration_ms INTEGER NOT NULL,
  lockouts INTEGER NOT NULL DEFAULT 1,
  last_locked_at_ms INTEGER NOT NULL
);
