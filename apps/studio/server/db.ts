/**
 * The `StudioStore` on D1, through Void's own database support. Only the
 * routes and the room import this; everything else programs to the
 * interface in accounts.ts, which the unit tests fake.
 */
import { and, count, db, eq } from "void/db";
import type { DrizzleD1Database } from "void/db";
import { createDb } from "void/db";

import { projects, sessions } from "../db/schema.ts";
import type * as schema from "../db/schema.ts";
import type { ProjectRecord, SessionRecord, StudioStore } from "./accounts.ts";

const storeFor = (database: DrizzleD1Database<typeof schema>): StudioStore => ({
  countProjects: async (accountId) => {
    const rows = await database
      .select({ value: count() })
      .from(projects)
      .where(eq(projects.accountId, accountId));

    return rows[0]?.value ?? 0;
  },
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
  insertProject: async (project: ProjectRecord) => {
    await database.insert(projects).values(project);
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
