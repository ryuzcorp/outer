CREATE TABLE `media` (
	`project_id` text NOT NULL,
	`hash` text NOT NULL,
	`account_id` text NOT NULL,
	`type` text NOT NULL,
	`size` integer NOT NULL,
	`created_at` integer NOT NULL,
	PRIMARY KEY(`project_id`, `hash`)
);
--> statement-breakpoint
CREATE INDEX `media_account_id_idx` ON `media` (`account_id`);--> statement-breakpoint
