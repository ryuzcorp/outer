import { index, integer, sqliteTable, text } from "void/schema-d1";

/**
 * Studio accounts and projects. Sessions hold only the session id's
 * SHA-256 (never the id itself); projects are addressed by random ids and
 * carry their owner's account id, so every authorization is one lookup.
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
