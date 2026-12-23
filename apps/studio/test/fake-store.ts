/**
 * A `StudioStore` in Maps, for tests that never touch D1. The drizzle
 * implementation in server/db.ts is exercised through preview builds.
 */
import { MAX_PROJECTS } from "../server/accounts.ts";
import type { ProjectRecord, StudioStore } from "../server/accounts.ts";

export interface FakeStore extends StudioStore {
  readonly projects: Map<string, ProjectRecord>;
}

export const fakeStore = (): FakeStore => {
  const projects = new Map<string, ProjectRecord>();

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
  };
};
