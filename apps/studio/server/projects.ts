/**
 * Studio projects: the API routes and the page loaders share this. Every
 * call proves the session again; the room seed and wipe run through the
 * `rooms` seam, which the routes wire to the live room and the tests fake.
 */
import type { JsonValue } from "areia/live";
import { checkName } from "areia/live";
import { Schema } from "effect";

import { authorizeSession, isProjectId, newProjectId } from "./accounts.ts";
import type { Authorized, StudioStore } from "./accounts.ts";
import type { StudioEnv } from "./auth.ts";
import { readSessionId } from "./auth.ts";
import { studioOrigin, unconfigured } from "./origin.ts";
import { BodyError, readJsonBody } from "./live/body.ts";
import { MAX_PROJECT_BODY_BYTES } from "./live/limits.ts";

/** What the live room must do when a project is created: write the starting content once. */
export interface ProjectSeed {
  readonly seed: (id: string) => Promise<void>;
}

/** What the live room must do when a project is deleted: wipe storage, close sockets. */
export interface ProjectWipe {
  /** True when any room state existed. */
  readonly destroy: (id: string) => Promise<boolean>;
}

/** One project as the list and the API answer it. */
export interface ProjectSummary {
  readonly id: string;
  readonly name: string;
  readonly updatedAt: number;
}

const unauthorized = (): Response =>
  Response.json({ error: "Sign in with Outer first." }, { status: 401 });

const notFound = (): Response => Response.json({ error: "not found" }, { status: 404 });

const badBody = (error: BodyError): Response =>
  Response.json(
    { error: error.status === 413 ? "the body is too large" : "the body must be JSON" },
    { status: error.status },
  );

/** The session behind the request, proved again. Null when signed out. */
const caller = (
  origin: string,
  req: Request,
  env: StudioEnv,
  store: StudioStore,
): Promise<Authorized | null> => {
  const id = readSessionId(origin, req);

  if (id === null) {
    return Promise.resolve(null);
  }

  return authorizeSession(store, env, id);
};

const NameBody = Schema.Struct({ name: Schema.String });

const decodeName = Schema.decodeUnknownSync(NameBody);

/**
 * A project name from an HTTP or MCP body: trimmed, then the shared
 * `checkName` rules, 1 to 80 characters. Null when it is not a string,
 * empty, too long or unprintable.
 */
export const cleanProjectName = (body: JsonValue | undefined): string | null => {
  let name: string;

  try {
    ({ name } = decodeName(body));
  } catch {
    return null;
  }

  const trimmed = name.trim();

  if (trimmed.length === 0 || trimmed.length > 80 || checkName(trimmed) !== null) {
    return null;
  }

  return trimmed;
};

const projectName = (body: JsonValue): string | null => cleanProjectName(body);

/**
 * A project create that must answer now: past the per-account cap, or
 * the room seed unreachable. The status rides along so the handler
 * stays a branch, not a second class.
 */
export class ProjectCreateError extends Error {
  readonly status: 403 | 503;

  constructor(status: 403 | 503) {
    super(status === 403 ? "at most 100 projects per account" : "the live room is not reachable");
    this.name = "ProjectCreateError";
    this.status = status;
  }
}

/**
 * Create a project row and seed its room once. Throws ProjectCreateError
 * past 100 projects (403) and when the seed fails (503, the row
 * is removed again); the HTTP and MCP routes answer those.
 */
export const createProjectRow = async (
  store: StudioStore,
  rooms: ProjectSeed,
  accountId: string,
  name: string,
  now: number = Date.now(),
): Promise<ProjectSummary> => {
  const project = { accountId, createdAt: now, id: newProjectId(), name, updatedAt: now };

  if (!(await store.insertProjectCapped(project))) {
    throw new ProjectCreateError(403);
  }

  try {
    await rooms.seed(project.id);
  } catch {
    await store.deleteProject(project.id, accountId);

    throw new ProjectCreateError(503);
  }

  return { id: project.id, name: project.name, updatedAt: project.updatedAt };
};

/** `POST /studio/projects`: create a project, seed its room once. */
export const createProject = async (
  req: Request,
  env: StudioEnv,
  store: StudioStore,
  rooms: ProjectSeed,
): Promise<Response> => {
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  const account = await caller(origin, req, env, store);

  if (account === null) {
    return unauthorized();
  }

  let body: JsonValue;

  try {
    body = await readJsonBody(req, MAX_PROJECT_BODY_BYTES);
  } catch (error) {
    return error instanceof BodyError
      ? badBody(error)
      : Response.json({ error: "the body must be JSON" }, { status: 400 });
  }

  const name = projectName(body);

  if (name === null) {
    return Response.json({ error: "a name of 1 to 80 characters is required" }, { status: 400 });
  }

  try {
    const project = await createProjectRow(store, rooms, account.accountId, name);

    return Response.json(project, { status: 201 });
  } catch (error) {
    if (error instanceof ProjectCreateError) {
      return Response.json({ error: error.message }, { status: error.status });
    }

    return Response.json({ error: "the live room is not reachable" }, { status: 503 });
  }
};

/** `PATCH /studio/projects/<id>`: rename. Another account's answers like unknown. */
export const renameProject = async (
  req: Request,
  env: StudioEnv,
  store: StudioStore,
  id: string,
): Promise<Response> => {
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  const account = await caller(origin, req, env, store);

  if (account === null) {
    return unauthorized();
  }

  // Not a generated id, not an address: 404 before the room is touched.
  if (!isProjectId(id)) {
    return notFound();
  }

  let body: JsonValue;

  try {
    body = await readJsonBody(req, MAX_PROJECT_BODY_BYTES);
  } catch (error) {
    return error instanceof BodyError
      ? badBody(error)
      : Response.json({ error: "the body must be JSON" }, { status: 400 });
  }

  const name = projectName(body);

  if (name === null) {
    return Response.json({ error: "a name of 1 to 80 characters is required" }, { status: 400 });
  }

  const renamed = await store.renameProject(id, account.accountId, name, Date.now());

  if (renamed === null) {
    return notFound();
  }

  return Response.json({ id: renamed.id, name: renamed.name, updatedAt: renamed.updatedAt });
};

/**
 * `DELETE /studio/projects/<id>`: remove the row first, then the room's
 * storage and its sockets. When the row is already gone but room storage
 * remains — an interrupted deletion — deleting again finishes the cleanup
 * instead of 404ing. Only a name with neither answers 404.
 */
export const deleteProject = async (
  req: Request,
  env: StudioEnv,
  store: StudioStore,
  rooms: ProjectWipe,
  id: string,
): Promise<Response> => {
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  const account = await caller(origin, req, env, store);

  if (account === null) {
    return unauthorized();
  }

  // Not a generated id, not an address: 404 before the room is touched,
  // so an interrupted deletion is only ever finished for a real id.
  if (!isProjectId(id)) {
    return notFound();
  }

  const removed = await store.deleteProject(id, account.accountId);

  if (!removed) {
    // The row is another account's: answer unknown without touching its
    // room. Only a missing row may mean an interrupted deletion, whose
    // cleanup deleting again completes.
    if ((await store.projectById(id)) !== null) {
      return notFound();
    }

    let destroyed = false;

    try {
      destroyed = await rooms.destroy(id);
    } catch {
      return Response.json({ error: "the live room is not reachable" }, { status: 503 });
    }

    if (!destroyed) {
      return notFound();
    }

    return Response.json({ id });
  }

  try {
    await rooms.destroy(id);
  } catch {
    return Response.json({ error: "the live room is not reachable" }, { status: 503 });
  }

  return Response.json({ id });
};

/** What `/` renders: nobody, or the account with its projects. */
export interface HomeProps {
  readonly account: { readonly displayName: string } | null;
  readonly projects: readonly ProjectSummary[];
}

export const homeProps = async (
  req: Request,
  env: StudioEnv,
  store: StudioStore,
  origin: string,
): Promise<HomeProps> => {
  const account = await caller(origin, req, env, store);

  if (account === null) {
    return { account: null, projects: [] };
  }

  return {
    account: { displayName: account.displayName },
    projects: await store.projectsByAccount(account.accountId),
  };
};

/** Whether `/p/<id>` may open: owned, or the same false for unknown, another's and signed-out. */
export const projectPageAllowed = async (
  req: Request,
  env: StudioEnv,
  store: StudioStore,
  id: string,
  origin: string,
): Promise<boolean> => {
  // Not a generated id, not an address: closed without proving anyone.
  if (!isProjectId(id)) {
    return false;
  }

  const account = await caller(origin, req, env, store);

  if (account === null) {
    return false;
  }

  const project = await store.projectById(id);

  return project !== null && project.accountId === account.accountId;
};
