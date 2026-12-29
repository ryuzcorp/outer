/**
 * Project pictures and sounds: bytes in the MEDIA R2 binding under
 * `<projectId>/<sha256>`, one row per project and hash in D1, one text
 * line in the document naming them (`areia/live` media). SVG stays an
 * ordinary text file, never media. The document line's name carries the
 * hash's first 8 hex digits, so another picture is always another path.
 *
 * Order for a new file is upload first, then the document line: the row
 * lands before its object, so a crash between the two over-counts the
 * quota instead of leaking uncounted bytes, and a repeated PUT heals the
 * missing object. At most 500 MB per account, enforced by the one
 * `insertMediaCapped` statement, so parallel uploads cannot pass the quota
 * together.
 */
import { MAX_MEDIA_BYTES, mediaTypeOf, parseMedia, sniffMedia } from "areia/live";
import type { MediaType } from "areia/live";

import { isProjectId } from "./accounts.ts";
import type { MediaRow, StudioStore } from "./accounts.ts";
import type { StudioEnv } from "./auth.ts";
import { BodyError, readBodyBytes } from "./live/body.ts";
import { studioOrigin, unconfigured } from "./origin.ts";
import { OuterFetchError } from "./oauth-client.ts";
import { currentAccount } from "./signin.ts";

/** At most this many media bytes per account. */
export const MEDIA_QUOTA_BYTES = 500 * 1024 * 1024;

/**
 * A swept row is this old before its bytes may go: undo in an open tab
 * may still need younger ones.
 */
export const MEDIA_RETAIN_MS = 7 * 24 * 3_600_000;

/** Candidates one quota cleanup considers; bounded work per request. */
const SWEEP_CANDIDATES = 50;

/** Project documents one quota cleanup reads; bounded work per request. */
const SWEEP_PROJECTS = 10;

/** Rows one quota cleanup deletes; the next over-quota upload sweeps again. */
const SWEEP_DELETES = 20;

/** What the media handlers need from R2; the worker passes its MEDIA binding. */
export interface MediaObject {
  readonly body: ReadableStream<Uint8Array>;
  readonly size: number;
}

export interface MediaListPage {
  readonly cursor?: string | undefined;
  readonly objects: readonly { readonly key: string }[];
  readonly truncated: boolean;
}

export interface MediaBucket {
  readonly delete: (key: string) => Promise<void>;
  readonly get: (key: string) => Promise<MediaObject | null>;
  readonly list: (options: {
    readonly cursor?: string;
    readonly limit?: number;
    readonly prefix?: string;
  }) => Promise<MediaListPage>;
  readonly put: (
    key: string,
    body: Uint8Array,
    options?: { readonly httpMetadata?: { readonly contentType?: string } },
  ) => Promise<void>;
}

/**
 * The MEDIA binding behind the worker env. The deploy always binds it;
 * the declared binding is an R2 bucket, which satisfies this seam.
 */
export const mediaBucketFrom = (env: { readonly MEDIA?: unknown }): MediaBucket =>
  // SAFETY: as above.
  env.MEDIA as MediaBucket;

/** What the quota cleanup needs from the live rooms: one project's files. */
export interface MediaRooms {
  /**
   * One project's files, or null when the room has nothing to show (a
   * deleted project, an unreachable room). Null keeps the rows: what a
   * cleanup cannot verify it never deletes.
   */
  readonly filesOf: (projectId: string) => Promise<Record<string, string> | null>;
}

const storeDown = (): Response =>
  Response.json({ error: "the media store is not reachable" }, { status: 503 });

const notFound = (): Response => Response.json({ error: "not found" }, { status: 404 });

/** The request's account, proved again at Outer; a 401 response when signed out. */
const callerOr = async (
  origin: string,
  req: Request,
  env: StudioEnv,
): Promise<{ readonly accountId: string; readonly displayName: string } | Response> => {
  try {
    return (
      (await currentAccount(req, env, origin)) ??
      Response.json({ error: "Sign in with Outer first." }, { status: 401 })
    );
  } catch (error) {
    if (error instanceof OuterFetchError) {
      return Response.json({ error: "Outer is not reachable right now." }, { status: 503 });
    }

    throw error;
  }
};

/**
 * Only the editor's own page may change media: our origin, or
 * `Sec-Fetch-Site: same-origin`, which page script cannot forge and a
 * foreign site never sends.
 */
const sameOrigin = (req: Request, origin: string): boolean =>
  req.headers.get("origin") === origin || req.headers.get("sec-fetch-site") === "same-origin";

/** True for 64 lowercase hex digits: a SHA-256 in the address. */
export const isMediaHash = (hash: string): boolean => /^[0-9a-f]{64}$/u.test(hash);

/** Where one project's bytes live: `<projectId>/<sha256>`. */
export const mediaKey = (projectId: string, hash: string): string => `${projectId}/${hash}`;

/** The SHA-256 of bytes that arrived, as 64 lowercase hex digits. */
const sha256Hex = async (bytes: Uint8Array<ArrayBuffer>): Promise<string> => {
  const digest = await crypto.subtle.digest("SHA-256", bytes);

  return [...new Uint8Array(digest)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
};

/** The hashes one project's document names through its media lines. */
const namedHashes = (files: Record<string, string>): Set<string> => {
  const named = new Set<string>();

  for (const [path, text] of Object.entries(files)) {
    if (mediaTypeOf(path) === null) {
      continue;
    }

    const ref = parseMedia(path, text);

    if (ref !== null) {
      named.add(ref.hash);
    }
  }

  return named;
};

/**
 * The account's media the named project does not use: rows this account
 * holds that are older than the retain window and named by no media line
 * in their own project's document. A project the account no longer holds
 * names nothing, so its old rows sweep too; a document the cleanup cannot
 * read keeps its rows. Bounded: at most SWEEP_CANDIDATES considered, at
 * most SWEEP_PROJECTS read, at most SWEEP_DELETES deleted.
 */
const unreferencedMedia = async (
  store: StudioStore,
  rooms: MediaRooms,
  accountId: string,
): Promise<MediaRow[]> => {
  const candidates = await store.staleMedia(
    accountId,
    Date.now() - MEDIA_RETAIN_MS,
    SWEEP_CANDIDATES,
  );

  if (candidates.length === 0) {
    return [];
  }

  const listed = await store.projectsByAccount(accountId);
  const owned = new Set(listed.map((project) => project.id));

  // One read per project, all at once: the room calls are independent.
  const wanted = [...new Set(candidates.map((row) => row.projectId))]
    .filter((id) => owned.has(id))
    .slice(0, SWEEP_PROJECTS);

  const fetched = await Promise.all(
    wanted.map(async (id) => {
      let files: Record<string, string> | null;

      try {
        files = await rooms.filesOf(id);
      } catch {
        files = null;
      }

      return [id, files] as const;
    }),
  );

  const hashesByProject = new Map(
    fetched.map(([id, files]) => [id, files === null ? null : namedHashes(files)] as const),
  );

  const unreferenced: MediaRow[] = [];

  for (const row of candidates) {
    if (owned.has(row.projectId)) {
      const hashes = hashesByProject.get(row.projectId);

      if (hashes !== undefined && hashes !== null && !hashes.has(row.hash)) {
        unreferenced.push(row);
      }
    } else {
      unreferenced.push(row);
    }

    if (unreferenced.length >= SWEEP_DELETES) {
      break;
    }
  }

  return unreferenced;
};

/**
 * Drop counted rows and their objects. The selection read each document
 * once: rows named there never reach this list, young rows are outside
 * the retain window, and what a cleanup cannot verify stays counted.
 * Orphaned objects wait for project deletion's prefix listing.
 */
const dropMediaRows = async (
  store: StudioStore,
  bucket: MediaBucket,
  rows: readonly MediaRow[],
): Promise<void> => {
  if (rows.length === 0) {
    return;
  }

  await store.deleteMediaRows(rows);
  await Promise.all(rows.map((row) => bucket.delete(mediaKey(row.projectId, row.hash))));
};

/**
 * `PUT /studio/projects/<id>/media/<sha256>`: store raw bytes under their
 * hash. Same-origin gate, signed in, project owned — one 404 for unknown
 * and not yours, before touching storage. Answers 201 the first time and
 * 200 when the bytes were already there. A repeated PUT heals a row whose
 * object never landed.
 */
export const putMedia = async (
  req: Request,
  env: StudioEnv,
  store: StudioStore,
  bucket: MediaBucket,
  rooms: MediaRooms,
  id: string,
  hash: string,
): Promise<Response> => {
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  if (!sameOrigin(req, origin)) {
    return Response.json({ error: "Not allowed from here." }, { status: 403 });
  }

  const proven = await callerOr(origin, req, env);

  if (proven instanceof Response) {
    return proven;
  }

  // Not a generated id or hash, not an address: 404 before anything is touched.
  if (!isProjectId(id) || !isMediaHash(hash)) {
    return notFound();
  }

  let project;

  try {
    project = await store.projectById(id);
  } catch {
    return storeDown();
  }

  if (project === null || project.accountId !== proven.accountId) {
    return notFound();
  }

  // The request's content type is ignored: `sniffMedia` decides the type
  // from the bytes.
  let bytes: Uint8Array<ArrayBuffer>;

  try {
    bytes = await readBodyBytes(req, MAX_MEDIA_BYTES);
  } catch (error) {
    if (error instanceof BodyError && error.status === 413) {
      return Response.json({ error: "the media is too large" }, { status: 413 });
    }

    throw error;
  }

  if ((await sha256Hex(bytes)) !== hash) {
    return Response.json({ error: "the bytes do not match the hash" }, { status: 409 });
  }

  const type: MediaType | null = sniffMedia(bytes);

  if (type === null) {
    return Response.json({ error: "media of this type is not allowed" }, { status: 415 });
  }

  const row: MediaRow = {
    accountId: proven.accountId,
    createdAt: Date.now(),
    hash,
    projectId: id,
    size: bytes.length,
    type,
  };

  return storeBytes(store, bucket, rooms, row, bytes);
};

/**
 * Count the row, then land the object: 201 the first time, 200 when the
 * bytes were already there — the same hash is the same bytes, so the
 * row's presence answers it. Past the quota the cleanup drops this
 * account's old unreferenced media first, then decides again; still past
 * it answers 507. A repeated PUT heals a row whose object never landed.
 */
const storeBytes = async (
  store: StudioStore,
  bucket: MediaBucket,
  rooms: MediaRooms,
  row: MediaRow,
  bytes: Uint8Array,
): Promise<Response> => {
  const { accountId, projectId, hash, size, type } = row;
  let status: 200 | 201;

  try {
    if (await store.insertMediaCapped(row, MEDIA_QUOTA_BYTES)) {
      status = 201;
    } else if ((await store.mediaByKey(projectId, hash).catch(() => null)) === null) {
      // Over quota: first drop this account's old media no document
      // names, then decide again. Bounded work per request.
      await dropMediaRows(store, bucket, await unreferencedMedia(store, rooms, accountId));

      if (!(await store.insertMediaCapped(row, MEDIA_QUOTA_BYTES))) {
        return Response.json({ error: "the account is full" }, { status: 507 });
      }

      status = 201;
    } else {
      status = 200;
    }

    // The project may have been deleted while the bytes came in.
    if ((await store.projectById(projectId)) === null) {
      await store.deleteMediaRows([row]);

      return notFound();
    }

    await bucket.put(mediaKey(projectId, hash), bytes, { httpMetadata: { contentType: type } });
  } catch {
    return storeDown();
  }

  return Response.json({ hash, size, type }, { status });
};

/**
 * `GET /studio/projects/<id>/media/<sha256>`: the bytes, owner only, with
 * the uniform 404 for unknown, not yours and not there alike. Bytes are
 * hostile input served from the editor's own origin, so they never act as
 * a page or script there: the stored type, nosniff, attachment, a
 * scriptless sandbox policy, same-origin resource policy, and an
 * immutable private cache entry.
 */
export const getMedia = async (
  req: Request,
  env: StudioEnv,
  store: StudioStore,
  bucket: MediaBucket,
  id: string,
  hash: string,
): Promise<Response> => {
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  const proven = await callerOr(origin, req, env);

  if (proven instanceof Response) {
    return proven;
  }

  if (!isProjectId(id) || !isMediaHash(hash)) {
    return notFound();
  }

  let project;
  let row;

  try {
    project = await store.projectById(id);
    row = project === null ? null : await store.mediaByKey(id, hash);
  } catch {
    return storeDown();
  }

  if (project === null || project.accountId !== proven.accountId) {
    return notFound();
  }

  if (row === null || row.accountId !== proven.accountId) {
    return notFound();
  }

  let object;

  try {
    object = await bucket.get(mediaKey(id, hash));
  } catch {
    return storeDown();
  }

  if (object === null) {
    return notFound();
  }

  return new Response(object.body, {
    headers: {
      "cache-control": "private, max-age=31536000, immutable",
      "content-length": String(object.size),
      "content-security-policy": "default-src 'none'; sandbox",
      "content-type": row.type,
      "cross-origin-resource-policy": "same-origin",
      "x-content-type-options": "nosniff",
      "content-disposition": "attachment",
    },
  });
};

/**
 * Deleting a project removes its media rows, then every object under its
 * prefix — the listing catches objects whose rows are already gone, so
 * finishing an interrupted deletion works too. True when any row or
 * object was removed.
 */
export const wipeProjectMedia = async (
  store: StudioStore,
  bucket: MediaBucket,
  projectId: string,
  accountId: string,
): Promise<boolean> => {
  const rows = await store.deleteProjectMedia(projectId, accountId);
  let cursor: string | undefined;
  let objects = false;

  for (;;) {
    // oxlint-disable-next-line no-await-in-loop -- pages follow the previous cursor.
    const page = await bucket.list({
      cursor,
      limit: 1000,
      prefix: `${projectId}/`,
    });

    if (page.objects.length > 0) {
      objects = true;
      // oxlint-disable-next-line no-await-in-loop -- each page's deletes land before the next page lists.
      await Promise.all(page.objects.map((object) => bucket.delete(object.key)));
    }

    if (!page.truncated) {
      break;
    }

    ({ cursor } = page);

    if (cursor === undefined) {
      break;
    }
  }

  return rows.length > 0 || objects;
};
