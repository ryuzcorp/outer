/**
 * A `StudioStore` in Maps, for tests that never touch D1. The drizzle
 * implementation in server/db.ts is exercised through preview builds.
 */
import { MAX_PROJECTS } from "../server/accounts.ts";
import type { MediaRow, ProjectRecord, StudioStore } from "../server/accounts.ts";

export interface FakeStore extends StudioStore {
  readonly projects: Map<string, ProjectRecord>;
  readonly media: Map<string, MediaRow>;
}

/** One media row's key: its project and hash. */
const mediaKey = (projectId: string, hash: string): string => `${projectId}/${hash}`;

export const fakeStore = (): FakeStore => {
  const projects = new Map<string, ProjectRecord>();
  const media = new Map<string, MediaRow>();

  return {
    insertProjectCapped: (project) => {
      const owned = [...projects.values()].filter(
        (entry) => entry.accountId === project.accountId,
      ).length;

      if (owned >= MAX_PROJECTS) {
        return Promise.resolve(false);
      }

      projects.set(project.id, project);

      return Promise.resolve(true);
    },
    deleteProject: (id, accountId) => {
      const project = projects.get(id);

      if (project === undefined || project.accountId !== accountId) {
        return Promise.resolve(false);
      }

      projects.delete(id);

      return Promise.resolve(true);
    },
    projectById: (id) => Promise.resolve(projects.get(id) ?? null),
    projects,
    projectsByAccount: (accountId) =>
      Promise.resolve(
        [...projects.values()]
          .filter((project) => project.accountId === accountId)
          .toSorted((a, b) => a.updatedAt - b.updatedAt),
      ),
    renameProject: (id, accountId, name, updatedAt) => {
      const project = projects.get(id);

      if (project === undefined || project.accountId !== accountId) {
        return Promise.resolve(null);
      }

      const renamed = { ...project, name, updatedAt };
      projects.set(id, renamed);

      return Promise.resolve(renamed);
    },
    media,
    mediaByKey: (projectId, hash) => Promise.resolve(media.get(mediaKey(projectId, hash)) ?? null),
    insertMediaCapped: (row, quotaBytes) => {
      if (media.has(mediaKey(row.projectId, row.hash))) {
        return Promise.resolve(false);
      }

      const held = [...media.values()]
        .filter((entry) => entry.accountId === row.accountId)
        .reduce((sum, entry) => sum + entry.size, 0);

      if (held + row.size > quotaBytes) {
        return Promise.resolve(false);
      }

      media.set(mediaKey(row.projectId, row.hash), row);

      return Promise.resolve(true);
    },
    deleteProjectMedia: (projectId, accountId) => {
      const gone = [...media.values()].filter(
        (entry) => entry.projectId === projectId && entry.accountId === accountId,
      );

      for (const row of gone) {
        media.delete(mediaKey(row.projectId, row.hash));
      }

      return Promise.resolve(gone);
    },
    staleMedia: (accountId, before, limit) =>
      Promise.resolve(
        [...media.values()]
          .filter((entry) => entry.accountId === accountId && entry.createdAt < before)
          .toSorted((a, b) => a.createdAt - b.createdAt)
          .slice(0, limit),
      ),
    deleteMediaRows: (rows) => {
      const gone: MediaRow[] = [];

      for (const row of rows) {
        const key = mediaKey(row.projectId, row.hash);
        const held = media.get(key);

        if (held !== undefined && held.accountId === row.accountId) {
          media.delete(key);
          gone.push(held);
        }
      }

      return Promise.resolve(gone);
    },
  };
};
