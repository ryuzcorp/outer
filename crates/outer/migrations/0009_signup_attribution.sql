-- First-touch signup attribution (#242): where a new account came from.
-- Nullable columns, written ONLY on the INSERT that creates the user row;
-- never updated after. `oauth_request` carries the pending values through
-- the authorize flow the same way `userId` already rides it.

ALTER TABLE user ADD COLUMN signupSource TEXT;
ALTER TABLE user ADD COLUMN signupMedium TEXT;
ALTER TABLE user ADD COLUMN signupCampaign TEXT;
ALTER TABLE user ADD COLUMN signupReferrer TEXT;
ALTER TABLE user ADD COLUMN signupLang TEXT;
ALTER TABLE user ADD COLUMN signupVia TEXT;

ALTER TABLE oauth_request ADD COLUMN srcSource TEXT;
ALTER TABLE oauth_request ADD COLUMN srcMedium TEXT;
ALTER TABLE oauth_request ADD COLUMN srcCampaign TEXT;
ALTER TABLE oauth_request ADD COLUMN srcReferrer TEXT;
ALTER TABLE oauth_request ADD COLUMN srcLang TEXT;
