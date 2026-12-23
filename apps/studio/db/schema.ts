import { index, integer, sqliteTable, text } from "void/schema-d1";

/**
 * Studio projects, the browser cookie's idempotency keys, and the
 * sessions table the token cookie replaced. Sessions is unused: the
 * cookie holds Outer's token itself now, proved again on every use.
 * Migrations are additive, so the table stays until a later release
 * drops it; nothing reads or writes it anymore.
 */
export const sessions = sqliteTable(
  "sessions",
  {
    createdAt: integer("created_at").notNull(),
    displayName: text("display_name"),
    expiresAt: integer("expires_at").notNull(),
    idHash: text("id_hash").primaryKey(),
    accountId: text("account_id").notNull(),
  },
  (table) => [index("sessions_account_id_idx").on(table.accountId)],
);

export const projects = sqliteTable(
  "projects",
  {
    accountId: text("account_id").notNull(),
    createdAt: integer("created_at").notNull(),
    id: text("id").primaryKey().notNull(),
    name: text("name").notNull(),
    updatedAt: integer("updated_at").notNull(),
  },
  (table) => [index("projects_account_id_idx").on(table.accountId)],
);

/**
 * Agent idempotency keys: one stored answer per account and key, so a
 * retried write answers the first result instead of applying twice.
 * Keys expire after a day; a retry of a pruned key runs again.
 */
export const agentKeys = sqliteTable(
  "agent_keys",
  {
    accountId: text("account_id").notNull(),
    answer: text("answer").notNull(),
    createdAt: integer("created_at").notNull(),
    key: text("key").primaryKey().notNull(),
  },
  (table) => [index("agent_keys_account_id_idx").on(table.accountId)],
);
