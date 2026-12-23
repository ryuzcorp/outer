/**
 * The `StudioStore` on D1, through Void's own database support. Only the
 * routes and the room import this; everything else programs to the
 * interface in accounts.ts, which the unit tests fake.
 */
import { and, db, eq, sql } from "void/db";
import type { DrizzleD1Database } from "void/db";
import { createDb } from "void/db";

import { projects, sessions } from "../db/schema.ts";
import type * as schema from "../db/schema.ts";
import { MAX_PROJECTS } from "./accounts.ts";
import type { ProjectRecord, SessionRecord, StudioStore } from "./accounts.ts";

const storeFor = (database: DrizzleD1Database<typeof schema>): StudioStore => ({
  deleteProject: async (id, accountId) => {
    const deleted = await database
      .delete(projects)
      .where(and(eq(projects.id, id), eq(projects.accountId, accountId)))
      .returning({ id: projects.id });

    return deleted.length > 0;
  },
  deleteSession: async (idHash) => {
    await database.delete(sessions).where(eq(sessions.idHash, idHash));
  },
  insertProjectCapped: async (project: ProjectRecord) => {
    // One statement, so concurrent creates cannot pass the cap together:
    // the row lands only when this account holds fewer than the max.
    const result = await database.run(
      sql`INSERT INTO projects (id, account_id, name, created_at, updated_at) SELECT ${project.id}, ${project.accountId}, ${project.name}, ${project.createdAt}, ${project.updatedAt} WHERE (SELECT COUNT(*) FROM projects WHERE account_id = ${project.accountId}) < ${MAX_PROJECTS}`,
    );

    return (result.meta?.changes ?? 0) > 0;
  },
  insertSession: async (session: SessionRecord) => {
    await database.insert(sessions).values(session);
  },
  projectById: async (id) => {
    const rows = await database.select().from(projects).where(eq(projects.id, id)).limit(1);

    return rows[0] ?? null;
  },
  projectsByAccount: (accountId) =>
    database
      .select()
      .from(projects)
      .where(eq(projects.accountId, accountId))
      .orderBy(projects.updatedAt),
  renameProject: async (id, accountId, name, updatedAt) => {
    const renamed = await database
      .update(projects)
      .set({ name, updatedAt })
      .where(and(eq(projects.id, id), eq(projects.accountId, accountId)))
      .returning();

    return renamed[0] ?? null;
  },
  sessionByHash: async (idHash) => {
    const rows = await database.select().from(sessions).where(eq(sessions.idHash, idHash)).limit(1);

    return rows[0] ?? null;
  },
});

/** The store on the ambient worker binding, for routes. */
export const store: StudioStore = storeFor(db);

/**
 * The store on an explicit D1 binding, for the live room: the Durable
 * Object reads the same tables through its own env, where the ambient
 * request-scoped binding is not the right handle.
 */
export const storeForDatabase = (d1: D1Database): StudioStore => storeFor(createDb(d1));
