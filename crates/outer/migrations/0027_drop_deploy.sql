-- Drop the local `deploy` ledger (alerts-hosted L-??).
--
-- Every app is hosted in Noite, and Noite owns deploy execution: nothing
-- writes this table anymore (the native pipeline is gone; the short-lived
-- follow-up ledger never shipped). The console Deploys view, `last_deploy`,
-- `open_app`, the deploy-failed deep link and the admin directory all read
-- Noite attempts directly; the moderation blocked-deploy queue keys on
-- `moderation_check` rows (gate stage, blocked verdict, Noite attempt id as
-- `deploy_id`); the release-handoff drain and the ops queue-depth check,
-- the only other readers, are deleted with it.
--
-- `moderation_check.deploy_id` keeps naming the Noite attempt a gate check
-- belongs to; it never referenced this table.

DROP TABLE deploy;
