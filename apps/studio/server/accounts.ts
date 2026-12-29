/**
 * Studio's projects and agent idempotency keys in D1. The `StudioStore`
 * interface is the only seam — the routes and the room use it, the
 * drizzle implementation lives in db.ts, and the tests fake it — so no
 * unit test imports worker-only modules. Studio keeps no sessions: the
 * browser cookie holds Outer's token itself, proved again on every use.
 */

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

/** One row of the `media` table: bytes named by content hash, owned by an account. */
export interface MediaRow {
  readonly accountId: string;
  readonly createdAt: number;
  readonly hash: string;
  readonly projectId: string;
  readonly size: number;
  readonly type: string;
}

/** What the routes and the room need from D1. */
export interface StudioStore {
  readonly deleteProject: (id: string, accountId: string) => Promise<boolean>;
  /**
   * Insert the project only when the account holds fewer than
   * MAX_PROJECTS, in one statement so concurrent creates cannot pass the
   * cap together. True when the row landed.
   */
  readonly insertProjectCapped: (project: ProjectRecord) => Promise<boolean>;
  readonly projectById: (id: string) => Promise<ProjectRecord | null>;
  readonly projectsByAccount: (accountId: string) => Promise<ProjectRecord[]>;
  readonly renameProject: (
    id: string,
    accountId: string,
    name: string,
    updatedAt: number,
  ) => Promise<ProjectRecord | null>;
  /** The media row for one project and hash, or null. */
  readonly mediaByKey: (projectId: string, hash: string) => Promise<MediaRow | null>;
  /**
   * Insert the media row only when the account's bytes plus this one stay
   * within the quota, in one statement so parallel uploads cannot pass the
   * quota together. True when the row landed; false when over quota or
   * the row is already there.
   */
  readonly insertMediaCapped: (row: MediaRow, quotaBytes: number) => Promise<boolean>;
  /**
   * Delete one project's rows of one account, answering what was there so
   * the caller can drop their objects too.
   */
  readonly deleteProjectMedia: (projectId: string, accountId: string) => Promise<MediaRow[]>;
  /**
   * This account's rows older than `before`, oldest first, at most
   * `limit`: the candidates one quota cleanup may consider. Bounded work
   * per request.
   */
  readonly staleMedia: (accountId: string, before: number, limit: number) => Promise<MediaRow[]>;
  /**
   * Delete exactly these rows when this account still holds them, answering
   * what was deleted so the caller drops only counted objects.
   */
  readonly deleteMediaRows: (rows: readonly MediaRow[]) => Promise<MediaRow[]>;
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

/**
 * The project id a call key names: the first 16 base-36 characters of the
 * SHA-256 over account id, NUL, key. Retrying a create with the same key
 * derives the same id, so the second attempt answers the existing row
 * instead of creating another — the same safety as the room's attempt
 * keys, with no table to prune. Different accounts hash differently, so
 * a key names at most one account's project.
 */
export const projectIdForKey = async (accountId: string, key: string): Promise<string> => {
  const digest = await crypto.subtle.digest(
    "SHA-256",
    new TextEncoder().encode(`${accountId}\0${key}`),
  );

  const bytes = new Uint8Array(digest).slice(0, 11);

  let n = 0n;

  for (const byte of bytes) {
    n = n * 256n + BigInt(byte);
  }

  return n.toString(36).padStart(16, "0").slice(0, 16);
};

/** A project name: free text, 1 to 80 characters. */
export const validProjectName = (name: string): boolean => name.length >= 1 && name.length <= 80;

/**
 * The name presence stamps on a connection: Outer only sets a display
 * name when the person chooses one, so anything blank falls back to a
 * stable suffix with no address in it.
 */
export const presenceName = (accountId: string, displayName: string | null): string =>
  displayName === null || displayName === "" ? `studio-${accountId.slice(-4)}` : displayName;
