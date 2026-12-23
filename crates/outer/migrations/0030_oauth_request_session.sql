-- Studio first-party sign-in binds each authorization code to the web
-- session that approved it, so the token exchange can refuse a code whose
-- session ended meanwhile. A deleted session NULLs the column (it never
-- cascades the pending row away); the exchange treats NULL as ended.
ALTER TABLE oauth_request ADD COLUMN sessionId TEXT REFERENCES session (id) ON DELETE SET NULL;
