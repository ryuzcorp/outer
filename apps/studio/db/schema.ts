import { index, integer, primaryKey, sqliteTable, text } from "void/schema-d1";

/**
 * Studio projects, and the sessions table the token cookie replaced.
 * Sessions is unused: the cookie holds Outer's token itself now, proved
 * again on every use. Migrations are additive, so the table stays until
 * a later release drops it; nothing reads or writes it anymore.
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
    id: text("id").primaryKey(),
    name: text("name").notNull(),
    updatedAt: integer("updated_at").notNull(),
  },
  (table) => [index("projects_account_id_idx").on(table.accountId)],
);

/**
 * Media bytes by content hash, one row per project and hash. The row is
 * the quota count and the GET `Content-Type`; the bytes live in the MEDIA
 * R2 binding under `<projectId>/<hash>`. Rows land before their object so
 * a crash between the two over-counts instead of leaking uncounted bytes,
 * and a repeated PUT heals the missing object.
 */
export const media = sqliteTable(
  "media",
  {
    accountId: text("account_id").notNull(),
    createdAt: integer("created_at").notNull(),
    hash: text("hash").notNull(),
    projectId: text("project_id").notNull(),
    size: integer("size").notNull(),
    type: text("type").notNull(),
  },
  (table) => [
    primaryKey({ columns: [table.projectId, table.hash] }),
    index("media_account_id_idx").on(table.accountId),
  ],
);
