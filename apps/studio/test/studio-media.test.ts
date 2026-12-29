/**
 * Media against the real worker: bytes behind PUT and GET, every refusal,
 * the quota edge against real D1, the orphan sweep, project deletion,
 * artboard-host 404s and a second account's 404s. The worker runs in a
 * Void test app with OUTER_URL at a two-account stub Outer; no browser is
 * needed because the session cookie bakes the token directly and the
 * worker proves it at the stub on every call.
 *
 * The harness recreates storage on reset, so no suite can restart the
 * worker underneath kept bytes; durability across restarts is a property
 * of the deployment's bucket, and here every request re-reads D1 and R2
 * instead of worker memory.
 */
import { createHash } from "node:crypto";
import { createServer } from "node:http";
import type { Server } from "node:http";
import { connect } from "node:net";
import path from "node:path";

import type { D1Database, R2Bucket } from "@cloudflare/workers-types";
import { Schema } from "effect";
import { afterAll, afterEach, beforeAll, expect, test } from "vite-plus/test";
import { createTestApp } from "void/testing";
import type { TestApp } from "void/testing";

import { tokenCookie } from "../server/auth.ts";
import { buildApp } from "./serve.ts";

const root = path.join(import.meta.dirname, "..");

/** Outer's answers by token: the stub proves these two, nothing else. */
interface StubOuter {
  readonly close: () => Promise<void>;
  readonly url: string;
}

const accountOf = (token: string): { id: string; name: string } | null => {
  if (token === "token-acct-1") {
    return { id: "acct-1", name: "Ada" };
  }

  if (token === "token-acct-9") {
    return { id: "acct-9", name: "Bo" };
  }

  return null;
};

const startStubOuter = (): Promise<StubOuter> => {
  const { promise, reject, resolve } = Promise.withResolvers<StubOuter>();

  const server: Server = createServer((req, res) => {
    if (req.url === "/oauth/account") {
      const authorization = req.headers.authorization ?? "";
      const token = authorization.startsWith("Bearer ") ? authorization.slice(7) : "";
      const account = accountOf(token);

      if (account === null) {
        res.writeHead(401, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: "invalid_token" }));

        return;
      }

      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          account_id: account.id,
          display_name: account.name,
          expires_at: Date.now() + 3_600_000,
          plan: "test",
        }),
      );

      return;
    }

    res.writeHead(404, { "content-type": "text/plain" });
    res.end("not here");
  });

  server.listen(0, "127.0.0.1", () => {
    const address = server.address();

    if (!(address instanceof Object)) {
      reject(new TypeError("the stub Outer is not listening on TCP"));

      return;
    }

    resolve({
      close: () =>
        new Promise<void>((done) => {
          server.close(() => done());
        }),
      url: `http://127.0.0.1:${address.port}`,
    });
  });

  return promise;
};

let outer: StubOuter;
let app: TestApp;

beforeAll(async () => {
  outer = await startStubOuter();
  await buildApp(root);
  app = await createTestApp({ root, vars: { OUTER_URL: outer.url } });
}, 300_000);

afterAll(async () => {
  await app?.[Symbol.asyncDispose]();
  await outer?.close();
});

// One account's quota spans its projects, so each test starts empty. The
// suite stores a handful of objects; one page holds them all.
afterEach(async () => {
  await d1().prepare("DELETE FROM media").run();

  const page = await r2().list({ limit: 1000 });
  await Promise.all(page.objects.map((object) => r2().delete(object.key)));
});

const originOf = (): string => app.url.href.replace(/\/+$/u, "");

const cookie = (token: string): string =>
  // Like a browser: the pair the real `Set-Cookie` bakes for this origin.
  tokenCookie(originOf(), token, 3600).split(";")[0] ?? "";

/** Minimal PNG bytes of exactly `size`: the header, then `fill`. */
const png = (size: number, fill = 0): Uint8Array => {
  const out = new Uint8Array(size);
  out.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  out.fill(fill, 8);

  return out;
};

/** A response's status, read off a variable: the lint forbids members off an await. */
const statusOf = async (answer: Promise<Response>): Promise<number> => {
  const response = await answer;

  return response.status;
};

const sha256 = (bytes: Uint8Array): string => createHash("sha256").update(bytes).digest("hex");

const d1 = (): D1Database => {
  const db = app.env["DB"];

  if (db === undefined || db === null) {
    throw new Error("the test app has no D1 binding");
  }

  // SAFETY: the app declares DB as a D1 binding; the test env hands it back.
  return db as D1Database;
};

const r2 = (): R2Bucket => {
  const bucket = app.env["MEDIA"];

  if (bucket === undefined || bucket === null) {
    throw new Error("the test app has no MEDIA binding");
  }

  // SAFETY: the app declares MEDIA as an R2 binding; the test env hands it back.
  return bucket as R2Bucket;
};

const put = (
  id: string,
  hash: string,
  body: Uint8Array | ReadableStream<Uint8Array>,
  token = "token-acct-1",
  extraHeaders: Record<string, string> = {},
): Promise<Response> => {
  const init: RequestInit & { duplex?: "half" } = {
    body: body instanceof ReadableStream ? body : new Blob([new Uint8Array(body).buffer]),
    headers: {
      cookie: cookie(token),
      origin: originOf(),
      "sec-fetch-site": "same-origin",
      ...extraHeaders,
    },
    method: "PUT",
  };

  if (body instanceof ReadableStream) {
    init.duplex = "half";
  }

  return app.fetch(`/studio/projects/${id}/media/${hash}`, init);
};

const get = (id: string, hash: string, token = "token-acct-1"): Promise<Response> =>
  app.fetch(`/studio/projects/${id}/media/${hash}`, {
    headers: { cookie: cookie(token) },
    method: "GET",
  });

const CreatedProject = Schema.Struct({ id: Schema.String });
const decodeCreated = Schema.decodeUnknownSync(CreatedProject);

const provision = async (name: string, token = "token-acct-1"): Promise<string> => {
  const response = await app.fetch("/studio/projects", {
    body: JSON.stringify({ name }),
    headers: { "content-type": "application/json", cookie: cookie(token) },
    method: "POST",
  });

  expect(response.status).toBe(201);

  return decodeCreated(await response.json()).id;
};

const usageOf = async (accountId: string): Promise<number> => {
  const row = await d1()
    .prepare("SELECT COALESCE(SUM(size), 0) AS held FROM media WHERE account_id = ?")
    .bind(accountId)
    .first<{ held: number }>();

  return row?.held ?? 0;
};

test("a PUT stores the bytes and the GET serves them with inert headers", async () => {
  const id = await provision("media-round-trip");
  const bytes = png(100, 1);
  const hash = sha256(bytes);

  const created = await put(id, hash, bytes);
  expect(created.status).toBe(201);
  expect(await created.json()).toEqual({ hash, size: 100, type: "image/png" });

  const repeated = await put(id, hash, bytes);
  expect(repeated.status).toBe(200);

  const answer = await get(id, hash);
  expect(answer.status).toBe(200);
  expect(new Uint8Array(await answer.arrayBuffer())).toEqual(bytes);
  expect(answer.headers.get("content-type")).toBe("image/png");
  expect(answer.headers.get("x-content-type-options")).toBe("nosniff");
  expect(answer.headers.get("content-disposition")).toBe("attachment");
  expect(answer.headers.get("content-security-policy")).toBe("default-src 'none'; sandbox");
  expect(answer.headers.get("cross-origin-resource-policy")).toBe("same-origin");
  expect(answer.headers.get("cache-control")).toBe("private, max-age=31536000, immutable");
});

test("refusals: signed out, cross-site, unknown, mismatch, type", async () => {
  const id = await provision("media-refusals");
  const bytes = png(10, 2);
  const hash = sha256(bytes);

  expect(await statusOf(put(id, hash, bytes, ""))).toBe(401);
  expect(await statusOf(get(id, hash, ""))).toBe(401);

  // Another website's requests arrive cross-site either way.
  const forged = await put(id, hash, bytes, "token-acct-1", {
    origin: "https://evil.test",
    "sec-fetch-site": "cross-site",
  });

  expect(forged.status).toBe(403);

  expect(await statusOf(put("0123456789abcdef", hash, bytes))).toBe(404);
  expect(await statusOf(get(id, `b${"a".repeat(63)}`))).toBe(404);

  const mismatch = await put(id, `b${"a".repeat(63)}`, bytes);
  expect(mismatch.status).toBe(409);

  const html = new TextEncoder().encode("<!doctype html><html></html>");
  expect(await statusOf(put(id, sha256(html), html))).toBe(415);
});

test("a chunked body past the cap refuses", async () => {
  const id = await provision("media-chunked");

  const flood = png(10 * 1024 * 1024 + 1, 3);

  const streamed = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(flood.subarray(0, 5 * 1024 * 1024));
      controller.enqueue(flood.subarray(5 * 1024 * 1024));
      controller.close();
    },
  });

  const over = await put(id, sha256(flood), streamed);
  expect(over.status).toBe(413);
  expect(await usageOf("acct-1")).toBeLessThan(10 * 1024 * 1024);
});

test("parallel uploads at the quota edge never exceed it together", async () => {
  const id = await provision("media-quota");
  const MB = 1024 * 1024;

  // Counted, not stored: row sizes are numbers, so the edge needs no bulk.
  // Single files cap at 10 MB, so three 10 MB uploads decide the edge.
  await d1()
    .prepare(
      "INSERT INTO media (project_id, hash, account_id, type, size, created_at) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(id, "e".repeat(64), "acct-1", "image/png", 480 * MB, Date.now())
    .run();

  const first = png(10 * MB, 4);
  const second = png(10 * MB, 5);
  const third = png(10 * MB, 6);

  const [one, two, three] = await Promise.all([
    put(id, sha256(first), first),
    put(id, sha256(second), second),
    put(id, sha256(third), third),
  ]);

  // 480 held: two 10 MB uploads fit, the third does not.
  expect([one.status, two.status, three.status].toSorted()).toEqual([201, 201, 507]);
  expect(await usageOf("acct-1")).toBeLessThanOrEqual(500 * MB);
});

test("a repeated PUT heals a row whose object never landed", async () => {
  const id = await provision("media-heal");
  const bytes = png(50, 7);
  const hash = sha256(bytes);

  expect(await statusOf(put(id, hash, bytes))).toBe(201);

  // The crash between row and object: the GET 404s.
  await r2().delete(`${id}/${hash}`);
  expect(await statusOf(get(id, hash))).toBe(404);

  expect(await statusOf(put(id, hash, bytes))).toBe(200);
  expect(await statusOf(get(id, hash))).toBe(200);
});

test("an old row without an object sweeps instead of counting forever", async () => {
  const id = await provision("media-orphan");
  const MB = 1024 * 1024;
  const orphan = "d".repeat(64);

  await d1()
    .prepare(
      "INSERT INTO media (project_id, hash, account_id, type, size, created_at) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(id, orphan, "acct-1", "image/png", MB, Date.now() - 8 * 24 * 3_600_000)
    .run();
  await d1()
    .prepare(
      "INSERT INTO media (project_id, hash, account_id, type, size, created_at) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(id, "e".repeat(64), "acct-1", "image/png", 499 * MB, Date.now())
    .run();

  expect(await usageOf("acct-1")).toBe(500 * MB);

  const fresh = png(100, 8);
  const answer = await put(id, sha256(fresh), fresh);

  expect(answer.status).toBe(201);

  const kept = await d1()
    .prepare("SELECT hash FROM media WHERE project_id = ?")
    .bind(id)
    .all<{ hash: string }>();

  expect(kept.results.map((row) => row.hash).toSorted()).toEqual(
    ["e".repeat(64), sha256(fresh)].toSorted(),
  );
});

test("deleting a project removes its rows and objects", async () => {
  const id = await provision("media-delete");
  const bytes = png(70, 9);
  const hash = sha256(bytes);

  expect(await statusOf(put(id, hash, bytes))).toBe(201);

  const done = await app.fetch(`/studio/projects/${id}`, {
    headers: { cookie: cookie("token-acct-1") },
    method: "DELETE",
  });

  expect(done.status).toBe(200);

  expect(await statusOf(get(id, hash))).toBe(404);

  const kept = await d1()
    .prepare("SELECT hash FROM media WHERE project_id = ?")
    .bind(id)
    .all<{ hash: string }>();

  expect(kept.results).toEqual([]);

  const listed = await r2().list({ prefix: `${id}/` });

  expect(listed.objects).toEqual([]);
});

test("artboard hosts answer 404 for both methods", async () => {
  const id = await provision("media-artboard");
  const bytes = png(20, 10);
  const hash = sha256(bytes);
  expect(await statusOf(put(id, hash, bytes))).toBe(201);

  const raw = (method: string): Promise<number> => {
    const { promise, reject, resolve } = Promise.withResolvers<number>();
    const { port } = new URL(originOf());

    const socket = connect(Number(port), "127.0.0.1", () => {
      socket.write(
        `${method} /studio/projects/${id}/media/${hash} HTTP/1.1\r\n` +
          `Host: s01--artboard.localhost:${port}\r\n` +
          `Cookie: ${cookie("token-acct-1")}\r\n` +
          "Content-Length: 0\r\n" +
          "Connection: close\r\n\r\n",
      );
    });

    let text = "";
    socket.on("data", (chunk: Buffer) => {
      text += chunk.toString("utf-8");
    });
    socket.on("close", () => {
      const status = Number(text.split(" ")[1]);

      if (Number.isInteger(status)) {
        resolve(status);
      } else {
        reject(new Error(`no status in ${JSON.stringify(text)}`));
      }
    });
    socket.on("error", reject);

    return promise;
  };

  expect(await raw("GET")).toBe(404);
  expect(await raw("PUT")).toBe(404);

  // The editor origin still serves the same bytes.
  expect(await statusOf(get(id, hash))).toBe(200);
});

test("a second account gets 404 for both methods", async () => {
  const id = await provision("media-theirs");
  const bytes = png(30, 11);
  const hash = sha256(bytes);
  expect(await statusOf(put(id, hash, bytes))).toBe(201);

  expect(await statusOf(put(id, hash, bytes, "token-acct-9"))).toBe(404);
  expect(await statusOf(get(id, hash, "token-acct-9"))).toBe(404);

  // The bytes are still theirs alone: the owner reads on.
  expect(await statusOf(get(id, hash))).toBe(200);
});
