/**
 * The `StudioStore` on D1, through Void's own database support. Only the
 * routes and the room import this; everything else programs to the
 * interface in accounts.ts, which the unit tests fake — so no unit test
 * imports worker-only modules.
 */
import { and, db, eq, or, sql } from "void/db";
import type { DrizzleD1Database } from "void/db";
import { createDb } from "void/db";

import { media, projects } from "../db/schema.ts";
import type * as schema from "../db/schema.ts";
import { MAX_PROJECTS } from "./accounts.ts";
import type { ProjectRecord, StudioStore } from "./accounts.ts";

const storeFor = (database: DrizzleD1Database<typeof schema>): StudioStore => ({
  deleteProject: async (id, accountId) => {
    const deleted = await database
      .delete(projects)
      .where(and(eq(projects.id, id), eq(projects.accountId, accountId)))
      .returning({ id: projects.id });

    return deleted.length > 0;
  },
  insertProjectCapped: async (project: ProjectRecord) => {
    // One statement, so concurrent creates cannot pass the cap together:
    // the row lands only when this account holds fewer than the max.
    const result = await database.run(
      sql`INSERT INTO projects (id, account_id, name, created_at, updated_at) SELECT ${project.id}, ${project.accountId}, ${project.name}, ${project.createdAt}, ${project.updatedAt} WHERE (SELECT COUNT(*) FROM projects WHERE account_id = ${project.accountId}) < ${MAX_PROJECTS}`,
    );

    return (result.meta?.changes ?? 0) > 0;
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
  mediaByKey: async (projectId, hash) => {
    const rows = await database
      .select()
      .from(media)
      .where(and(eq(media.projectId, projectId), eq(media.hash, hash)))
      .limit(1);

    return rows[0] ?? null;
  },
  insertMediaCapped: async (row, quotaBytes) => {
    // One statement, so parallel uploads cannot pass the quota together:
    // the row lands only when this account's bytes plus this one stay
    // within the quota. A present row lands nowhere, which the caller
    // reads as over quota or already there and tells apart by re-reading.
    const result = await database.run(
      sql`INSERT INTO media (project_id, hash, account_id, type, size, created_at) SELECT ${row.projectId}, ${row.hash}, ${row.accountId}, ${row.type}, ${row.size}, ${row.createdAt} WHERE (SELECT COALESCE(SUM(size), 0) FROM media WHERE account_id = ${row.accountId}) + ${row.size} <= ${quotaBytes} ON CONFLICT (project_id, hash) DO NOTHING`,
    );

    return (result.meta?.changes ?? 0) > 0;
  },
  deleteProjectMedia: (projectId, accountId) =>
    database
      .delete(media)
      .where(and(eq(media.projectId, projectId), eq(media.accountId, accountId)))
      .returning(),
  staleMedia: (accountId, before, limit) =>
    database
      .select()
      .from(media)
      .where(and(eq(media.accountId, accountId), sql`${media.createdAt} < ${before}`))
      .orderBy(media.createdAt)
      .limit(limit),
  deleteMediaRows: (rows) => {
    if (rows.length === 0) {
      return Promise.resolve([]);
    }

    // One statement: the row set is small and fixed, and every clause
    // re-checks ownership, so a row that changed hands mid-sweep keeps
    // its bytes instead of losing them.
    const matches = rows.map((row) =>
      and(
        eq(media.projectId, row.projectId),
        eq(media.hash, row.hash),
        eq(media.accountId, row.accountId),
      ),
    );

    return database
      .delete(media)
      .where(or(...matches))
      .returning();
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
