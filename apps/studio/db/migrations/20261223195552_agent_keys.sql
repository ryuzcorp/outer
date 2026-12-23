-- The sessions table stays, unused, until a later release drops it: this migration must stay additive while the old version still runs.
CREATE TABLE `agent_keys` (
	`account_id` text NOT NULL,
	`answer` text NOT NULL,
	`created_at` integer NOT NULL,
	`key` text PRIMARY KEY NOT NULL
);
--> statement-breakpoint
CREATE INDEX `agent_keys_account_id_idx` ON `agent_keys` (`account_id`);--> statement-breakpoint
