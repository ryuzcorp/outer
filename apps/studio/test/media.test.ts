/**
 * Media handlers against the fake store: every refusal, two-account
 * ownership, wrong hashes, lying and missing lengths, repeated PUTs, the
 * quota cleanup, and project deletion. The real worker (D1, R2, rooms)
 * proves the same over HTTP in studio-media.test.ts.
 */
import { createHash } from "node:crypto";

import { formatMedia, mediaPath } from "areia/live";
import { afterEach, beforeEach, expect, test } from "vite-plus/test";

import { isProjectId } from "../server/accounts.ts";
import type { StudioEnv } from "../server/auth.ts";
import { tokenCookie } from "../server/auth.ts";
import type { MediaBucket } from "../server/media.ts";
import { getMedia, isMediaHash, putMedia, wipeProjectMedia } from "../server/media.ts";
import { deleteProject } from "../server/projects.ts";
import { clearTokenCache } from "../server/studio-token.ts";
import { fakeStore } from "./fake-store.ts";
import type { FakeStore } from "./fake-store.ts";

const ORIGIN = "https://studio.test";
const env: StudioEnv = { OUTER_URL: "https://outer.test", STUDIO_ORIGIN: ORIGIN };

/** Outer's answers by token: the stub proves these two, nothing else. */
const tokenAccounts = new Map<string, { accountId: string; displayName: string }>([
  ["token-acct-1", { accountId: "acct-1", displayName: "Ada" }],
  ["token-acct-9", { accountId: "acct-9", displayName: "Bo" }],
]);

const realFetch = globalThis.fetch;

beforeEach(() => {
  clearTokenCache();
  // SAFETY: the stub only answers the account endpoint; every other
  // request rides the real fetch untouched.
  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    if (String(input).endsWith("/oauth/account")) {
      const authorization = new Headers(init?.headers).get("authorization") ?? "";
      const token = authorization.startsWith("Bearer ") ? authorization.slice(7) : "";
      const account = tokenAccounts.get(token);

      if (account === undefined) {
        return Response.json({ error: "invalid_token" }, { status: 401 });
      }

      return Response.json({
        account_id: account.accountId,
        display_name: account.displayName,
        expires_at: Date.now() + 3_600_000,
        plan: "test",
      });
    }

    const passthrough = await realFetch(input, init);

    return passthrough;
  }) as typeof fetch;
});

afterEach(() => {
  globalThis.fetch = realFetch;
});

const signed = (account = "acct-1"): string =>
  // Like a browser: the pair the real `Set-Cookie` bakes for this origin.
  tokenCookie(ORIGIN, `token-${account}`, 3600).split(";")[0] ?? "";

/** Minimal PNG bytes of exactly `size`: the header, then `fill`. */
const png = (size: number, fill = 0): Uint8Array => {
  const out = new Uint8Array(size);
  out.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  out.fill(fill, 8);

  return out;
};

const sha256 = (bytes: Uint8Array): string => createHash("sha256").update(bytes).digest("hex");

interface FakeObject {
  readonly bytes: Uint8Array;
  readonly contentType?: string;
}

interface FakeBucket extends MediaBucket {
  readonly objects: Map<string, FakeObject>;
}

const fakeBucket = (): FakeBucket => {
  const objects = new Map<string, FakeObject>();

  return {
    objects,
    delete: (key) => {
      objects.delete(key);

      return Promise.resolve();
    },
    get: (key) => {
      const found = objects.get(key);

      if (found === undefined) {
        return Promise.resolve(null);
      }

      return Promise.resolve({
        body: new Blob([new Uint8Array(found.bytes).buffer]).stream(),
        size: found.bytes.length,
      });
    },
    // Cursor is the last key seen, like R2's: deleting listed keys never
    // shifts the pages still to come.
    list: ({ cursor, limit = 1000, prefix = "" }) => {
      const keys = [...objects.keys()].filter((key) => key.startsWith(prefix)).toSorted();
      const at = cursor === undefined ? 0 : keys.indexOf(cursor) + 1;
      const page = keys.slice(at, at + limit);
      const last = page.at(-1);

      return Promise.resolve({
        ...(at + limit < keys.length && last !== undefined ? { cursor: last } : null),
        objects: page.map((key) => ({ key })),
        truncated: at + limit < keys.length,
      });
    },
    put: (key, body, options) => {
      objects.set(key, { bytes: body, contentType: options?.httpMetadata?.contentType });

      return Promise.resolve();
    },
  };
};

const PROJECT = "aaaaaaaaaaaaaaaa";
const OTHER = "bbbbbbbbbbbbbbbb";

const own = async (store: FakeStore, id = PROJECT, accountId = "acct-1"): Promise<void> => {
  await store.insertProjectCapped({
    accountId,
    createdAt: Date.now(),
    id,
    name: "site",
    updatedAt: Date.now(),
  });
};

/** A request body for bytes: an exact copy, so the digest hashes these bytes only. */
const blobOf = (bytes: Uint8Array): Blob => new Blob([new Uint8Array(bytes).buffer]);

/** A response's status, read off a variable: the lint forbids members off an await. */
const statusOf = async (answer: Promise<Response>): Promise<number> => {
  const response = await answer;

  return response.status;
};

const put = (
  store: FakeStore,
  bucket: MediaBucket,
  cookie: string,
  id: string,
  hash: string,
  body: Uint8Array,
  headers: Record<string, string> = {},
  files: Record<string, string> = {},
): Promise<Response> =>
  putMedia(
    new Request(`http://studio.test/studio/projects/${id}/media/${hash}`, {
      body: blobOf(body),
      headers: { cookie, origin: ORIGIN, ...headers },
      method: "PUT",
    }),
    env,
    store,
    bucket,
    { filesOf: () => Promise.resolve(files) },
    id,
    hash,
  );

const get = (
  store: FakeStore,
  bucket: MediaBucket,
  cookie: string,
  id: string,
  hash: string,
): Promise<Response> =>
  getMedia(
    new Request(`http://studio.test/studio/projects/${id}/media/${hash}`, {
      headers: { cookie },
      method: "GET",
    }),
    env,
    store,
    bucket,
    id,
    hash,
  );

test("a PUT stores the bytes and the GET serves them with inert headers", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);

  const bytes = png(100);
  const hash = sha256(bytes);

  const created = await put(store, bucket, signed(), PROJECT, hash, bytes);
  expect(created.status).toBe(201);
  expect(await created.json()).toEqual({ hash, size: 100, type: "image/png" });

  const repeated = await put(store, bucket, signed(), PROJECT, hash, bytes);
  expect(repeated.status).toBe(200);
  expect(await repeated.json()).toEqual({ hash, size: 100, type: "image/png" });

  const answer = await get(store, bucket, signed(), PROJECT, hash);
  expect(answer.status).toBe(200);
  expect(new Uint8Array(await answer.arrayBuffer())).toEqual(bytes);
  expect(answer.headers.get("content-type")).toBe("image/png");
  expect(answer.headers.get("x-content-type-options")).toBe("nosniff");
  expect(answer.headers.get("content-disposition")).toBe("attachment");
  expect(answer.headers.get("content-security-policy")).toBe("default-src 'none'; sandbox");
  expect(answer.headers.get("cross-origin-resource-policy")).toBe("same-origin");
  expect(answer.headers.get("cache-control")).toBe("private, max-age=31536000, immutable");
});

test("signed out is 401 and cross-site writes are 403", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);

  const bytes = png(10);
  const hash = sha256(bytes);

  expect(await statusOf(put(store, bucket, "", PROJECT, hash, bytes))).toBe(401);
  expect(await statusOf(get(store, bucket, "", PROJECT, hash))).toBe(401);

  const forged = await put(store, bucket, signed(), PROJECT, hash, bytes, {
    origin: "https://evil.test",
  });

  expect(forged.status).toBe(403);
  expect(store.media.size).toBe(0);

  // The fetch gate passes the same-origin check on its own.
  const fetched = await put(store, bucket, signed(), PROJECT, hash, bytes, {
    "sec-fetch-site": "same-origin",
    origin: "null",
  });

  expect(fetched.status).toBe(201);
});

test("unknown ids, other accounts and bad hashes are one 404", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store, PROJECT, "acct-1");
  await own(store, OTHER, "acct-9");

  const bytes = png(10);
  const hash = sha256(bytes);
  await put(store, bucket, signed(), PROJECT, hash, bytes);

  const other = signed("acct-9");

  // Another account's project answers like an unknown one, both methods.
  expect(await statusOf(put(store, bucket, other, PROJECT, hash, bytes))).toBe(404);
  expect(await statusOf(get(store, bucket, other, PROJECT, hash))).toBe(404);
  // Another account cannot overwrite the row by naming the same bytes.
  expect(await statusOf(put(store, bucket, other, OTHER, hash, bytes))).toBe(201);

  // Unknown projects, malformed ids and hashes: 404 before storage moves.
  expect(await statusOf(put(store, bucket, signed(), "0123456789abcdef", hash, bytes))).toBe(404);
  expect(await statusOf(put(store, bucket, signed(), "nope", hash, bytes))).toBe(404);
  expect(await statusOf(put(store, bucket, signed(), PROJECT, "nope", bytes))).toBe(404);
  expect(await statusOf(get(store, bucket, signed(), PROJECT, "nope"))).toBe(404);
  expect(await statusOf(get(store, bucket, signed(), "0123456789abcdef", hash))).toBe(404);
  expect(isProjectId("0123456789abcdef")).toBe(true);
  expect(isMediaHash(hash)).toBe(true);
});

test("the bytes must match the hash", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);

  const bytes = png(10);

  const mismatch = await put(store, bucket, signed(), PROJECT, `b${"a".repeat(63)}`, bytes);
  expect(mismatch.status).toBe(409);
  expect(store.media.size).toBe(0);
});

test("a lying length 413s before the body is read, and so does a flood", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);

  const bytes = png(10);
  const hash = sha256(bytes);

  // Declared 11 MB, sent 10 bytes: refused on the header alone.
  const lied = await put(store, bucket, signed(), PROJECT, hash, bytes, {
    "content-length": String(11 * 1024 * 1024),
  });

  expect(lied.status).toBe(413);
  expect(store.media.size).toBe(0);

  // No length at all, but past 10 MB on the wire: the stream cap refuses.
  const flood = new Uint8Array(10 * 1024 * 1024 + 1);
  flood.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

  const streamed = (): ReadableStream<Uint8Array> =>
    new ReadableStream({
      start(controller) {
        controller.enqueue(flood.subarray(0, 5 * 1024 * 1024));
        controller.enqueue(flood.subarray(5 * 1024 * 1024));
        controller.close();
      },
    });

  // No content-length: chunked, like a live upload. Undici needs the
  // half-duplex flag for stream bodies, which the DOM type omits.
  const init: RequestInit & { duplex: "half" } = {
    body: streamed(),
    duplex: "half",
    headers: { cookie: signed(), origin: ORIGIN },
    method: "PUT",
  };

  const over = await putMedia(
    new Request(`http://studio.test/studio/projects/${PROJECT}/media/${sha256(flood)}`, init),
    env,
    store,
    bucket,
    { filesOf: () => Promise.resolve({}) },
    PROJECT,
    sha256(flood),
  );

  expect(over.status).toBe(413);
  expect(store.media.size).toBe(0);
});

test("a project deleted while its upload comes in keeps nothing", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);

  const bytes = png(100);
  const { insertMediaCapped } = store;

  const racing: FakeStore = {
    ...store,
    insertMediaCapped: async (row, quota) => {
      await store.deleteProject(PROJECT, "acct-1");

      return insertMediaCapped(row, quota);
    },
  };

  const answer = await put(racing, bucket, signed(), PROJECT, sha256(bytes), bytes);

  expect(answer.status).toBe(404);
  expect(store.media.size).toBe(0);
  expect(bucket.objects.size).toBe(0);
});

test("only the allowed types land, by their bytes", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);

  const html = new TextEncoder().encode("<!doctype html><html></html><p>hi</p>");
  expect(await statusOf(put(store, bucket, signed(), PROJECT, sha256(html), html))).toBe(415);

  const svg = new TextEncoder().encode('<svg xmlns="http://www.w3.org/2000/svg"></svg>');
  expect(await statusOf(put(store, bucket, signed(), PROJECT, sha256(svg), svg))).toBe(415);

  // AAC shares MP3's first byte; MP4 video shares the ftyp box: neither lands.
  const aac = new Uint8Array([
    0xff, 0xf1, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
  ]);

  expect(await statusOf(put(store, bucket, signed(), PROJECT, sha256(aac), aac))).toBe(415);

  const mp4 = new TextEncoder().encode("....ftypisom....mdat....................");
  expect(await statusOf(put(store, bucket, signed(), PROJECT, sha256(mp4), mp4))).toBe(415);

  // Empty bytes hash but name nothing: 415, and nothing is counted.
  const empty = new Uint8Array(0);
  expect(await statusOf(put(store, bucket, signed(), PROJECT, sha256(empty), empty))).toBe(415);
  expect(store.media.size).toBe(0);
});

test("a repeated PUT heals a row whose object never landed", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);

  const bytes = png(50);
  const hash = sha256(bytes);
  expect(await statusOf(put(store, bucket, signed(), PROJECT, hash, bytes))).toBe(201);

  // The crash between row and object: the row counts the bytes, the GET 404s.
  bucket.objects.delete(`${PROJECT}/${hash}`);
  expect(await statusOf(get(store, bucket, signed(), PROJECT, hash))).toBe(404);

  const healed = await put(store, bucket, signed(), PROJECT, hash, bytes);
  expect(healed.status).toBe(200);
  expect(await statusOf(get(store, bucket, signed(), PROJECT, hash))).toBe(200);
});

test("parallel PUTs of the same bytes count once and answer 201 plus 200", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);

  const bytes = png(60);
  const hash = sha256(bytes);

  const [first, second] = await Promise.all([
    put(store, bucket, signed(), PROJECT, hash, bytes),
    put(store, bucket, signed(), PROJECT, hash, bytes),
  ]);

  expect([first.status, second.status].toSorted()).toEqual([200, 201]);
  expect(store.media.size).toBe(1);
  expect(bucket.objects.size).toBe(1);
});

/**
 * Fill the account with counted bytes: row sizes are numbers, so the
 * quota edge is reachable without storing half a gigabyte. The objects
 * behind counted rows stay tiny; the quota counts rows, not the bucket.
 */
const fill = (store: FakeStore, bytes: number, hash: string): void => {
  store.media.set(`${PROJECT}/${hash}`, {
    accountId: "acct-1",
    createdAt: Date.now(),
    hash,
    projectId: PROJECT,
    size: bytes,
    type: "image/png",
  });
};

test("over quota sweeps this account's old unreferenced media, then decides again", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);

  const MB = 1024 * 1024;
  const old = Date.now() - 8 * 24 * 3_600_000;
  const stale = png(100, 1);
  const staleHash = sha256(stale);

  // An old row nothing names: swept. An old row the document still
  // names: kept. Another account's old rows: never swept.
  store.media.set(`${PROJECT}/${staleHash}`, {
    accountId: "acct-1",
    createdAt: old,
    hash: staleHash,
    projectId: PROJECT,
    size: 10 * MB,
    type: "image/png",
  });
  bucket.objects.set(`${PROJECT}/${staleHash}`, { bytes: stale });

  const named = png(50, 2);
  const namedHash = sha256(named);
  store.media.set(`${PROJECT}/${namedHash}`, {
    accountId: "acct-1",
    createdAt: old,
    hash: namedHash,
    projectId: PROJECT,
    size: 490 * MB,
    type: "image/png",
  });

  const files = {
    [mediaPath("media/named.png", namedHash)]: formatMedia({
      hash: namedHash,
      size: 50,
      type: "image/png",
    }),
  };

  const fresh = png(100, 3);
  const freshHash = sha256(fresh);

  // 500 MB counted, 100 bytes fresh: only the sweep fits it.
  const swept = await putMedia(
    new Request(`http://studio.test/studio/projects/${PROJECT}/media/${freshHash}`, {
      body: blobOf(fresh),
      headers: { cookie: signed(), origin: ORIGIN },
      method: "PUT",
    }),
    env,
    store,
    bucket,
    { filesOf: () => Promise.resolve(files) },
    PROJECT,
    freshHash,
  );

  expect(swept.status).toBe(201);
  expect(store.media.has(`${PROJECT}/${staleHash}`)).toBe(false);
  expect(bucket.objects.has(`${PROJECT}/${staleHash}`)).toBe(false);
  expect(store.media.has(`${PROJECT}/${namedHash}`)).toBe(true);
});

test("young rows, named rows and other accounts' rows survive the sweep", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);
  await own(store, OTHER, "acct-9");

  const MB = 1024 * 1024;

  const young = png(10, 4);
  const youngHash = sha256(young);
  store.media.set(`${PROJECT}/${youngHash}`, {
    accountId: "acct-1",
    createdAt: Date.now(),
    hash: youngHash,
    projectId: PROJECT,
    size: 300 * MB,
    type: "image/png",
  });

  const foreign = png(10, 5);
  const foreignHash = sha256(foreign);
  store.media.set(`${OTHER}/${foreignHash}`, {
    accountId: "acct-9",
    createdAt: Date.now() - 8 * 24 * 3_600_000,
    hash: foreignHash,
    projectId: OTHER,
    size: 300 * MB,
    type: "image/png",
  });
  bucket.objects.set(`${OTHER}/${foreignHash}`, { bytes: foreign });

  // Counted to the edge: 300 MB young plus 200 MB filler.
  fill(store, 200 * MB, "c".repeat(64));

  const fresh = png(10, 6);
  const freshHash = sha256(fresh);
  const full = await put(store, bucket, signed(), PROJECT, freshHash, fresh);

  expect(full.status).toBe(507);
  expect(store.media.has(`${PROJECT}/${youngHash}`)).toBe(true);
  expect(store.media.has(`${OTHER}/${foreignHash}`)).toBe(true);

  // An old row the document still names is kept too, even past the edge.
  const named = png(10, 7);
  const namedHash = sha256(named);
  store.media.set(`${PROJECT}/${namedHash}`, {
    accountId: "acct-1",
    createdAt: Date.now() - 8 * 24 * 3_600_000,
    hash: namedHash,
    projectId: PROJECT,
    size: 300 * MB,
    type: "image/png",
  });

  const kept = await putMedia(
    new Request(`http://studio.test/studio/projects/${PROJECT}/media/${freshHash}`, {
      body: blobOf(fresh),
      headers: { cookie: signed(), origin: ORIGIN },
      method: "PUT",
    }),
    env,
    store,
    bucket,
    {
      filesOf: () =>
        Promise.resolve({
          [mediaPath("media/named.png", namedHash)]: formatMedia({
            hash: namedHash,
            size: 10,
            type: "image/png",
          }),
        }),
    },
    PROJECT,
    freshHash,
  );

  expect(kept.status).toBe(507);
  expect(store.media.has(`${PROJECT}/${namedHash}`)).toBe(true);
});

test("bytes dropped mid-race read as missing until they are uploaded again", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);

  const MB = 1024 * 1024;
  const old = png(100, 1);
  const oldHash = sha256(old);

  fill(store, 490 * MB, "c".repeat(64));
  store.media.set(`${PROJECT}/${oldHash}`, {
    accountId: "acct-1",
    createdAt: Date.now() - 8 * 24 * 3_600_000,
    hash: oldHash,
    projectId: PROJECT,
    size: 10 * MB,
    type: "image/png",
  });
  bucket.objects.set(`${PROJECT}/${oldHash}`, { bytes: old });

  // Nothing names the bytes, before and after: the sweep drops them, and
  // the upload that triggered it fits into the freed room.
  const fresh = png(100, 3);
  const freshHash = sha256(fresh);

  const swept = await putMedia(
    new Request(`http://studio.test/studio/projects/${PROJECT}/media/${freshHash}`, {
      body: blobOf(fresh),
      headers: { cookie: signed(), origin: ORIGIN },
      method: "PUT",
    }),
    env,
    store,
    bucket,
    { filesOf: () => Promise.resolve({}) },
    PROJECT,
    freshHash,
  );

  expect(swept.status).toBe(201);
  expect(store.media.has(`${PROJECT}/${oldHash}`)).toBe(false);
  expect(bucket.objects.has(`${PROJECT}/${oldHash}`)).toBe(false);

  // The document still names the dropped bytes: the person sees a broken
  // picture until the bytes are uploaded again. With room under the quota
  // a repeated upload heals the line.
  expect(await statusOf(get(store, bucket, signed(), PROJECT, oldHash))).toBe(404);

  store.media.delete(`${PROJECT}/${"c".repeat(64)}`);
  expect(await statusOf(put(store, bucket, signed(), PROJECT, oldHash, old))).toBe(201);
  expect(await statusOf(get(store, bucket, signed(), PROJECT, oldHash))).toBe(200);
});

test("a counted row without an object sweeps instead of counting forever", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);

  const MB = 1024 * 1024;
  const orphanHash = "d".repeat(64);

  // The crash between row and object, a week ago: counted, unreferenced,
  // never landed. Young filler holds the rest of the quota.
  store.media.set(`${PROJECT}/${orphanHash}`, {
    accountId: "acct-1",
    createdAt: Date.now() - 8 * 24 * 3_600_000,
    hash: orphanHash,
    projectId: PROJECT,
    size: MB,
    type: "image/png",
  });
  fill(store, 499 * MB, "c".repeat(64));

  const fresh = png(100, 3);
  const freshHash = sha256(fresh);

  const answer = await putMedia(
    new Request(`http://studio.test/studio/projects/${PROJECT}/media/${freshHash}`, {
      body: blobOf(fresh),
      headers: { cookie: signed(), origin: ORIGIN },
      method: "PUT",
    }),
    env,
    store,
    bucket,
    { filesOf: () => Promise.resolve({}) },
    PROJECT,
    freshHash,
  );

  // The orphan is old and named by nothing, so the sweep takes it and the
  // upload fits: no row counts forever.
  expect(answer.status).toBe(201);
  expect(store.media.has(`${PROJECT}/${orphanHash}`)).toBe(false);
});

test("parallel uploads at the quota edge never exceed it together", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);

  const MB = 1024 * 1024;
  fill(store, 500 * MB - 100, "c".repeat(64));

  const first = png(60, 8);
  const second = png(60, 9);

  const [one, two] = await Promise.all([
    put(store, bucket, signed(), PROJECT, sha256(first), first),
    put(store, bucket, signed(), PROJECT, sha256(second), second),
  ]);

  // Both claim 60 past an edge 100 short of the quota: one lands, one 507s.
  expect([one.status, two.status].toSorted()).toEqual([201, 507]);

  const held = [...store.media.values()]
    .filter((row) => row.accountId === "acct-1")
    .reduce((sum, row) => sum + row.size, 0);

  expect(held).toBeLessThanOrEqual(500 * MB);
});

test("deleting a project removes its media rows and objects", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);

  const bytes = png(70);
  const hash = sha256(bytes);
  expect(await statusOf(put(store, bucket, signed(), PROJECT, hash, bytes))).toBe(201);

  const rooms = { destroy: (_id: string): Promise<boolean> => Promise.resolve(true) };

  const done = await deleteProject(
    new Request(`http://studio.test/studio/projects/${PROJECT}`, {
      headers: { cookie: signed() },
      method: "DELETE",
    }),
    env,
    store,
    rooms,
    bucket,
    PROJECT,
  );

  expect(done.status).toBe(200);
  expect(store.media.size).toBe(0);
  expect(bucket.objects.size).toBe(0);
  expect(await statusOf(get(store, bucket, signed(), PROJECT, hash))).toBe(404);
});

test("an interrupted deletion finishes media the row no longer names", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();

  // The row is gone (deleted earlier) but its object survived the crash.
  const bytes = png(80);
  const hash = sha256(bytes);
  bucket.objects.set(`${PROJECT}/${hash}`, { bytes });

  // Nothing of yours, nothing of anyone's: unknown ids still 404.
  const rooms = { destroy: (_id: string): Promise<boolean> => Promise.resolve(false) };

  const remove = (cookie: string, id: string): Promise<Response> =>
    deleteProject(
      new Request(`http://studio.test/studio/projects/${id}`, {
        headers: { cookie },
        method: "DELETE",
      }),
      env,
      store,
      rooms,
      bucket,
      id,
    );

  expect(await statusOf(remove(signed(), "0123456789abcdef"))).toBe(404);

  // Media rows without a project row finish, and answer finished.
  store.media.set(`${PROJECT}/${hash}`, {
    accountId: "acct-1",
    createdAt: Date.now() - 8 * 24 * 3_600_000,
    hash,
    projectId: PROJECT,
    size: bytes.length,
    type: "image/png",
  });

  expect(await statusOf(remove(signed(), PROJECT))).toBe(200);
  expect(store.media.size).toBe(0);
  expect(bucket.objects.size).toBe(0);
});

test("the project wipe pages through the listing", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();

  for (let index = 0; index < 2500; index += 1) {
    bucket.objects.set(`${PROJECT}/${index.toString(16).padStart(64, "0")}`, {
      bytes: png(8),
    });
  }

  expect(await wipeProjectMedia(store, bucket, PROJECT, "acct-1")).toBe(true);
  expect(bucket.objects.size).toBe(0);
  expect(await wipeProjectMedia(store, bucket, PROJECT, "acct-1")).toBe(false);
});

test("a missing object reads as not there, and a foreign row stays hidden", async () => {
  const store = fakeStore();
  const bucket = fakeBucket();
  await own(store);

  const bytes = png(20);
  const hash = sha256(bytes);

  store.media.set(`${PROJECT}/${hash}`, {
    accountId: "acct-1",
    createdAt: Date.now(),
    hash,
    projectId: PROJECT,
    size: bytes.length,
    type: "image/png",
  });

  // A counted row with no object: 404, not a 500.
  expect(await statusOf(get(store, bucket, signed(), PROJECT, hash))).toBe(404);

  // The project is yours but the row is another account's: still 404.
  store.media.set(`${PROJECT}/${hash}`, {
    accountId: "acct-9",
    createdAt: Date.now(),
    hash,
    projectId: PROJECT,
    size: bytes.length,
    type: "image/png",
  });

  expect(await statusOf(get(store, bucket, signed(), PROJECT, hash))).toBe(404);
});
