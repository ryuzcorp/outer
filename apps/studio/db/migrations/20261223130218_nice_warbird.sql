CREATE TABLE `projects` (
	`account_id` text NOT NULL,
	`created_at` integer NOT NULL,
	`id` text PRIMARY KEY NOT NULL,
	`name` text NOT NULL,
	`updated_at` integer NOT NULL
);
--> statement-breakpoint
CREATE INDEX `projects_account_id_idx` ON `projects` (`account_id`);--> statement-breakpoint
CREATE TABLE `sessions` (
	`created_at` integer NOT NULL,
	`display_name` text,
	`expires_at` integer NOT NULL,
	`id_hash` text PRIMARY KEY NOT NULL,
	`account_id` text NOT NULL
);
--> statement-breakpoint
CREATE INDEX `sessions_account_id_idx` ON `sessions` (`account_id`);