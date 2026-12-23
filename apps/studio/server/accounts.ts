/**
 * Studio's own accounts: sessions and projects in D1. The `StudioStore`
 * interface is the only seam — the routes and the room use it, the
 * drizzle implementation lives in db.ts, and the tests fake it — so no
 * unit test imports worker-only modules.
 */
import { accountAllowed, hashId, randomId, SESSION_TTL_MS } from "./auth.ts";
import type { StudioEnv } from "./auth.ts";

/** One row of the `sessions` table. */
export interface SessionRecord {
  readonly accountId: string;
  readonly createdAt: number;
  readonly displayName: string | null;
  readonly expiresAt: number;
  readonly idHash: string;
}

/** One row of the `projects` table. */
export interface ProjectRecord {
  readonly accountId: string;
  readonly createdAt: number;
  readonly id: string;
  readonly name: string;
  readonly updatedAt: number;
}

/** Who the session proves, after the expiry and allowlist checks. */
export interface Authorized {
  readonly accountId: string;
  readonly displayName: string;
  readonly idHash: string;
}

/** What the routes and the room need from D1. */
export interface StudioStore {
  readonly deleteProject: (id: string, accountId: string) => Promise<boolean>;
  readonly deleteSession: (idHash: string) => Promise<void>;
  /**
   * Insert the project only when the account holds fewer than
   * MAX_PROJECTS, in one statement so concurrent creates cannot pass the
   * cap together. True when the row landed.
   */
  readonly insertProjectCapped: (project: ProjectRecord) => Promise<boolean>;
  readonly insertSession: (session: SessionRecord) => Promise<void>;
  readonly projectById: (id: string) => Promise<ProjectRecord | null>;
  readonly projectsByAccount: (accountId: string) => Promise<ProjectRecord[]>;
  readonly renameProject: (
    id: string,
    accountId: string,
    name: string,
    updatedAt: number,
  ) => Promise<ProjectRecord | null>;
  readonly sessionByHash: (idHash: string) => Promise<SessionRecord | null>;
}

/** At most this many projects per account. */
export const MAX_PROJECTS = 100;

const PROJECT_ID_LENGTH = 16;
const PROJECT_ID_ALPHABET = "abcdefghijklmnopqrstuvwxyz0123456789";
const PROJECT_ID_PATTERN = /^[a-z0-9]{16}$/u;

/**
 * A fresh project id: 16 lowercase letters and digits, 82 bits, never
 * chosen by the user. The name is free text and never part of the address.
 */
export const newProjectId = (): string => {
  const bytes = crypto.getRandomValues(new Uint8Array(PROJECT_ID_LENGTH));

  return [...bytes].map((byte) => PROJECT_ID_ALPHABET[byte % PROJECT_ID_ALPHABET.length]).join("");
};

/**
 * A generated project id, never user input: only these name a room. Anything
 * else — the limits room, a tombstone key, a path probe — is refused before
 * any room is touched.
 */
export const isProjectId = (id: string): boolean => PROJECT_ID_PATTERN.test(id);

/** A project name: free text, 1 to 80 characters. */
export const validProjectName = (name: string): boolean => name.length >= 1 && name.length <= 80;

/**
 * Prove the session id: look up its hash, drop it when expired, and
 * refuse accounts the instance no longer allows. Removing an id from
 * `STUDIO_ACCOUNTS` cuts access on the next request, not at sign-out.
 */
export const authorizeSession = async (
  store: StudioStore,
  env: StudioEnv,
  id: string,
  now: number = Date.now(),
): Promise<Authorized | null> => authorizeSessionHash(store, env, await hashId(id), now);

/** Prove a session from its stored hash, for rechecks that kept no cookie. */
export const authorizeSessionHash = async (
  store: StudioStore,
  env: StudioEnv,
  idHash: string,
  now: number = Date.now(),
): Promise<Authorized | null> => {
  const session = await store.sessionByHash(idHash);

  if (session === null) {
    return null;
  }

  if (session.expiresAt <= now) {
    await store.deleteSession(idHash);

    return null;
  }

  if (!accountAllowed(env, session.accountId)) {
    return null;
  }

  return {
    accountId: session.accountId,
    // Presence needs a name with no address in it: Outer only sets one
    // when the person chooses it, and it falls back to a stable suffix.
    displayName:
      session.displayName === null || session.displayName === ""
        ? `studio-${session.accountId.slice(-4)}`
        : session.displayName,
    idHash,
  };
};

/** Mint a session row for an account Outer just proved. */
export const mintSession = async (
  store: StudioStore,
  accountId: string,
  displayName: string | null,
  now: number = Date.now(),
): Promise<string> => {
  const id = randomId();

  await store.insertSession({
    accountId,
    createdAt: now,
    displayName,
    expiresAt: now + SESSION_TTL_MS,
    idHash: await hashId(id),
  });

  return id;
};
