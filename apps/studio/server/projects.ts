/**
 * Studio projects: the API routes and the page loaders share this. Every
 * call proves the token again at Outer; the room seed and wipe run
 * through the `rooms` seam, which the routes wire to the live room and
 * the tests fake.
 */
import type { JsonValue } from "areia/live";
import { checkName } from "areia/live";
import { Schema } from "effect";

import { isProjectId, newProjectId, projectIdForKey } from "./accounts.ts";
import type { ProjectRecord, StudioStore } from "./accounts.ts";
import type { StudioEnv } from "./auth.ts";
import { OuterFetchError } from "./oauth-client.ts";
import { studioOrigin, unconfigured } from "./origin.ts";
import { currentAccount } from "./signin.ts";
import { BodyError, readJsonBody } from "./live/body.ts";
import { MAX_PROJECT_BODY_BYTES } from "./live/limits.ts";
import type { MediaBucket } from "./media.ts";
import { wipeProjectMedia } from "./media.ts";

/** What a new project starts from: blank (one empty page), or the example. */
export type ProjectStart = "blank" | "example";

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

const unavailable = (): Response =>
  Response.json({ error: "Outer is not reachable right now." }, { status: 503 });

const notFound = (): Response => Response.json({ error: "not found" }, { status: 404 });

const badBody = (error: BodyError): Response =>
  Response.json(
    { error: error.status === 413 ? "the body is too large" : "the body must be JSON" },
    { status: error.status },
  );

/**
 * The token behind the request, proved again at Outer. Null when signed
 * out; throws when Outer is unreachable, which callers answer as 503.
 */
const caller = (
  origin: string,
  req: Request,
  env: StudioEnv,
): Promise<{ readonly accountId: string; readonly displayName: string } | null> =>
  currentAccount(req, env, origin);

/**
 * Prove the caller, or the answer its failure earns: 401 signed out,
 * 503 when Outer is unreachable. Anything else throws, loudly.
 */
const callerOr = async (
  origin: string,
  req: Request,
  env: StudioEnv,
): Promise<{ readonly accountId: string; readonly displayName: string } | Response> => {
  try {
    return (await caller(origin, req, env)) ?? unauthorized();
  } catch (error) {
    if (error instanceof OuterFetchError) {
      return unavailable();
    }

    throw error;
  }
};

const NameBody = Schema.Struct({ name: Schema.String });

const decodeName = Schema.decodeUnknownSync(NameBody);

const StartBody = Schema.Struct({
  start: Schema.optional(Schema.Literals(["blank", "example"])),
});

const decodeStart = Schema.decodeUnknownSync(StartBody);

/** What a new project starts from: blank unless the body says otherwise, null when unknown. */
const projectStart = (body: JsonValue): ProjectStart | null => {
  try {
    return decodeStart(body).start ?? "blank";
  } catch {
    return null;
  }
};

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
 * is removed again); the HTTP and agent routes answer those.
 *
 * With a key the call is safe to retry: the key derives the id, so a
 * repeated key meets the existing row instead of creating another — the
 * same safety as the room's attempt keys, with no table to prune. The
 * cap still holds atomically: concurrent creates share the one capped
 * insert, and a lost primary-key race re-reads the winner.
 */
export const createProjectRow = async (
  store: StudioStore,
  rooms: ProjectSeed,
  accountId: string,
  name: string,
  key: string | null = null,
  now: number = Date.now(),
): Promise<ProjectSummary> => {
  const project = {
    accountId,
    createdAt: now,
    id: key === null ? newProjectId() : await projectIdForKey(accountId, key),
    name,
    updatedAt: now,
  };

  // A retry meets its own row: the first call's answer, verbatim.
  const existing = await store.projectById(project.id);

  if (existing !== null) {
    if (existing.accountId !== accountId) {
      // A different account's row under a derived id: only a SHA-256
      // collision names it, so this fails loudly instead of answering
      // across accounts.
      throw new Error(`project id ${project.id} belongs to another account`);
    }

    return { id: existing.id, name: existing.name, updatedAt: existing.updatedAt };
  }

  let inserted: boolean;

  try {
    inserted = await store.insertProjectCapped(project);
  } catch (error) {
    // A concurrent same-key create landed first: answer its row.
    const raced = await store.projectById(project.id);

    if (raced !== null && raced.accountId === accountId) {
      return { id: raced.id, name: raced.name, updatedAt: raced.updatedAt };
    }

    throw error;
  }

  if (!inserted) {
    // Past the cap — or a same-key create landed between the read and
    // the insert. The row decides which.
    const raced = await store.projectById(project.id);

    if (raced !== null && raced.accountId === accountId) {
      return { id: raced.id, name: raced.name, updatedAt: raced.updatedAt };
    }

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
  seedFrom: (start: ProjectStart) => ProjectSeed,
): Promise<Response> => {
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  const proven = await callerOr(origin, req, env);

  if (proven instanceof Response) {
    return proven;
  }

  const account = proven;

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

  const start = projectStart(body);

  if (start === null) {
    return Response.json({ error: 'start must be "blank" or "example"' }, { status: 400 });
  }

  try {
    const project = await createProjectRow(store, seedFrom(start), account.accountId, name);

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

  const proven = await callerOr(origin, req, env);

  if (proven instanceof Response) {
    return proven;
  }

  const account = proven;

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
 * storage and its sockets, then the project's media rows and objects.
 * When the row is already gone but room or media storage remains — an
 * interrupted deletion — deleting again finishes the cleanup instead of
 * 404ing. Only a name with neither answers 404.
 */
export const deleteProject = async (
  req: Request,
  env: StudioEnv,
  store: StudioStore,
  rooms: ProjectWipe,
  bucket: MediaBucket,
  id: string,
): Promise<Response> => {
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  const proven = await callerOr(origin, req, env);

  if (proven instanceof Response) {
    return proven;
  }

  const account = proven;

  // Not a generated id, not an address: 404 before the room is touched,
  // so an interrupted deletion is only ever finished for a real id.
  if (!isProjectId(id)) {
    return notFound();
  }

  const removed = await store.deleteProject(id, account.accountId);

  // The row is another account's: answer unknown without touching its
  // room. Only a missing row may mean an interrupted deletion, whose
  // cleanup deleting again completes.
  if (!removed && (await store.projectById(id)) !== null) {
    return notFound();
  }

  // Media rows and objects finish the same way: only this account's
  // rows ever delete here, and the prefix listing only ever names this
  // project's orphans, so another account's bytes are never touched.
  // Either kind of residue finished counts as finished.
  let destroyed = false;
  let wiped = false;

  try {
    destroyed = await rooms.destroy(id);
  } catch {
    return Response.json({ error: "the live room is not reachable" }, { status: 503 });
  }

  try {
    wiped = await wipeProjectMedia(store, bucket, id, account.accountId);
  } catch {
    return Response.json({ error: "the media store is not reachable" }, { status: 503 });
  }

  if (!removed && !destroyed && !wiped) {
    return notFound();
  }

  return Response.json({ id });
};

/** What `/` renders when the token proves: the account with its projects. */
export interface HomeProps {
  readonly account: { readonly displayName: string };
  readonly projects: readonly ProjectSummary[];
}

/** Where `/` sends a signed-out browser: back here after the trip. */
export const homeSignIn = (req: Request): string =>
  `/auth/sign-in?next=${encodeURIComponent(new URL(req.url).pathname + new URL(req.url).search)}`;

/**
 * What `/` renders, or the answer its failure earns: without a valid
 * token straight to sign-in (the loader answers the 302 itself), Outer
 * trouble as a 503.
 */
export const homeProps = async (
  req: Request,
  env: StudioEnv,
  store: StudioStore,
  origin: string,
): Promise<HomeProps | Response> => {
  let account;

  try {
    account = await caller(origin, req, env);
  } catch (error) {
    if (error instanceof OuterFetchError) {
      return unavailable();
    }

    throw error;
  }

  if (account === null) {
    return new Response(null, {
      headers: { Location: homeSignIn(req) },
      status: 302,
    });
  }

  return {
    account: { displayName: account.displayName },
    projects: await store.projectsByAccount(account.accountId),
  };
};

/**
 * What `/p/<id>` answers before it opens: null to open, a 302 to
 * sign-in without a valid token, a 404 for unknown ids and other
 * accounts' projects (never telling those apart).
 */
export const projectPageResponse = async (
  req: Request,
  env: StudioEnv,
  store: StudioStore,
  id: string,
  origin: string,
): Promise<Response | ProjectRecord> => {
  // Not a generated id, not an address: closed without proving anyone.
  if (!isProjectId(id)) {
    return notFound();
  }

  let account;

  try {
    account = await caller(origin, req, env);
  } catch (error) {
    if (error instanceof OuterFetchError) {
      return unavailable();
    }

    throw error;
  }

  if (account === null) {
    return new Response(null, {
      headers: { Location: homeSignIn(req) },
      status: 302,
    });
  }

  const project = await store.projectById(id);

  if (project === null || project.accountId !== account.accountId) {
    return notFound();
  }

  return project;
};
