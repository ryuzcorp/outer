/**
 * Outer's agent endpoint against a built worker: the secret gates every
 * call, broken envelopes are 400, program mistakes are 200 with the
 * signature, and the nine calls run against a real room. Per-account call counting is
 * pinned at the unit level; artboard hosts never reach the endpoint.
 */
import path from "node:path";

import type { JsonValue } from "areia/live";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";
import { createTestApp } from "void/testing";

import type { DurableStorage, StoredValue } from "../server/live/durable.ts";
import type { RoomActionContext } from "../server/live/room-actions.ts";
import { agentTake } from "../server/live/room-actions.ts";
import { buildApp } from "./serve.ts";

const SECRET = "test-agent-secret-32-chars-minimum-ok";

test("an account holds 600 agent calls a minute, then waits", async () => {
  const data = new Map<string, StoredValue>();

  const storage: DurableStorage = {
    delete: (key) => {
      data.delete(key);

      return Promise.resolve(true);
    },
    get: (key) => Promise.resolve(data.get(key)),
    list: ({ prefix }) =>
      Promise.resolve(new Map([...data].filter(([key]) => key.startsWith(prefix)))),
    put: (key, value) => {
      data.set(key, value);

      return Promise.resolve();
    },
  };

  const ctx: RoomActionContext = {
    params: { project: "limits" },
    room: {
      getConnection: (_id: string) => {
        // The call budget below never looks a connection up.
      },
      getConnections: () => [],
    },
    storage,
  };

  for (let index = 0; index < 600; index += 1) {
    // eslint-disable-next-line no-await-in-loop -- the minute fills one call at a time, in order.
    const taken = await agentTake(ctx, "acct-1");

    expect(taken.ok).toBe(true);
  }

  const capped = await agentTake(ctx, "acct-1");

  expect(capped.ok).toBe(false);

  const other = await agentTake(ctx, "acct-2");

  expect(other.ok).toBe(true);
});

const root = path.join(import.meta.dirname, "..");

let app: Awaited<ReturnType<typeof createTestApp>>;
let bare: Awaited<ReturnType<typeof createTestApp>>;
let base: string;

beforeAll(async () => {
  await buildApp(root);
  app = await createTestApp({
    root,
    vars: { OUTER_URL: "https://outer.test", STUDIO_SECRET: SECRET },
  });
  bare = await createTestApp({ root, vars: { OUTER_URL: "https://outer.test" } });
  base = app.url.href.replace(/\/+$/u, "");
}, 240_000);

afterAll(async () => {
  await app[Symbol.asyncDispose]();
  await bare[Symbol.asyncDispose]();
});

const call = (body: JsonValue, secret: string | null = SECRET, origin = base): Promise<Response> =>
  fetch(`${origin}/agent`, {
    body: JSON.stringify(body),
    headers: {
      ...(secret === null ? null : { authorization: `Bearer ${secret}` }),
      "content-type": "application/json",
    },
    method: "POST",
  });

const answerOf = async (response: Response): Promise<{ error?: string; value?: JsonValue }> =>
  // SAFETY: the agent endpoint always answers `{ value }` or `{ error }` JSON on 200.
  (await response.json()) as { error?: string; value?: JsonValue };

test("without a secret the endpoint does not exist, with a wrong one it refuses", async () => {
  const missing = await fetch(`${bare.url.href.replace(/\/+$/u, "")}/agent`, {
    body: JSON.stringify({ account_id: "a1", args: [], key: "k", name: "projects" }),
    headers: { authorization: `Bearer ${SECRET}`, "content-type": "application/json" },
    method: "POST",
  });

  expect(missing.status).toBe(404);

  const none = await call({ account_id: "a1", args: [], key: "k", name: "projects" }, null);
  expect(none.status).toBe(401);

  // A cookie but no secret is still 401: browsers cannot use this endpoint.
  const cookie = await fetch(`${base}/agent`, {
    body: JSON.stringify({ account_id: "a1", args: [], key: "k", name: "projects" }),
    headers: { "content-type": "application/json", cookie: "studio_session=fake" },
    method: "POST",
  });

  expect(cookie.status).toBe(401);

  const wrong = await call({ account_id: "a1", args: [], key: "k", name: "projects" }, "wrong");
  expect(wrong.status).toBe(401);

  // Same length or not: only the exact secret opens the endpoint.
  const sameLength = await call(
    { account_id: "a1", args: [], key: "k", name: "projects" },
    "w".repeat(SECRET.length),
  );

  expect(sameLength.status).toBe(401);
});

test("broken envelopes are 400, program mistakes are 200 with the signature", async () => {
  const malformed: JsonValue[] = [
    {},
    { account_id: "a1", args: [], name: "projects" },
    { account_id: "a1", args: "nope", key: "k", name: "projects" },
    { account_id: "a1", args: [], key: "", name: "projects" },
  ];

  for (const body of malformed) {
    // eslint-disable-next-line no-await-in-loop -- each malformed body earns its own answer.
    const answer = await call(body);

    expect(answer.status).toBe(400);
  }

  const unknown = await call({ account_id: "a1", args: ["x"], key: "k", name: "teleport" });

  expect(unknown.status).toBe(400);
  expect(await answerOf(unknown)).toEqual({ error: "the call is malformed" });

  // A program mistake is the program's to fix: 200, the signature, the reason.
  const missing = await call({ account_id: "a1", args: ["only-project"], key: "k", name: "read" });

  expect(missing.status).toBe(200);
  expect(await answerOf(missing)).toEqual({
    error: "studio.read takes (project, file): Missing key at [1]",
  });

  const wrongType = await call({
    account_id: "a1",
    args: ["p000000000000001", "a.tsx", 42],
    key: "k",
    name: "write",
  });

  expect(wrongType.status).toBe(200);
  expect(await answerOf(wrongType)).toEqual({
    error: "studio.write takes (project, file, text): Expected string at [2]",
  });

  const unknownOp = await call({
    account_id: "a1",
    args: ["p000000000000001", [{ op: "frobnicate" }]],
    key: "k",
    name: "update",
  });

  expect(unknownOp.status).toBe(200);
  const opAnswer = await answerOf(unknownOp);
  expect(opAnswer.error ?? "").toContain("studio.update takes (project, ops)");

  const extra = await call({ account_id: "a1", args: ["x"], key: "k", name: "projects" });

  expect(extra.status).toBe(200);
  expect(await answerOf(extra)).toEqual({
    error: "studio.projects takes (): Expected no arguments",
  });
});

test("the nine calls run against a real room, with the key honored", async () => {
  const created = await call({
    account_id: "a1",
    args: ["Rooms"],
    key: "create-1",
    name: "createProject",
  });

  expect(created.status).toBe(200);

  const createdAnswer = await answerOf(created);
  // SAFETY: createProject answers the new project's id and name.
  const project = createdAnswer.value as { id: string; name: string };
  expect(project.name).toBe("Rooms");
  expect(project.id).toMatch(/^[a-z0-9]{16}$/u);

  // The same key answers the first project instead of creating another.
  const replayed = await call({
    account_id: "a1",
    args: ["Other name"],
    key: "create-1",
    name: "createProject",
  });

  expect(await answerOf(replayed)).toEqual({ value: project });

  const listed = await call({ account_id: "a1", args: [], key: "list-1", name: "projects" });
  const listedAnswer = await answerOf(listed);
  // SAFETY: projects answers the id list.
  const projects = listedAnswer.value as { id: string }[];

  expect(projects.filter((entry) => entry.id === project.id)).toHaveLength(1);

  const { id } = project;

  const at = (
    name: string,
    args: JsonValue,
    key = `k-${name}-${Math.random()}`,
  ): Promise<Response> => call({ account_id: "a1", args, key, name });

  const wrote = await answerOf(
    await at("write", [id, "a.tsx", "export default function A() { return 1; }\n"], "write-1"),
  );

  expect(wrote).toEqual({ value: { file: "a.tsx" } });

  // A second write of the same path refuses with the closest text.
  const twice = await answerOf(await at("write", [id, "a.tsx", "other\n"], "write-2"));
  expect(twice.error).toContain("already exists");
  expect(twice.error).toContain("closest");

  const text = await answerOf(await at("read", [id, "a.tsx"]));
  expect(text).toEqual({ value: "export default function A() { return 1; }\n" });

  const missing = await answerOf(await at("read", [id, "gone.tsx"]));
  expect(missing.error).toContain("gone.tsx");

  const edited = await answerOf(
    await at("edit", [id, "a.tsx", "return 1;", "return 2;"], "edit-1"),
  );

  expect(edited).toEqual({ value: { file: "a.tsx" } });

  const miss = await answerOf(await at("edit", [id, "a.tsx", "nothing here", "x"], "edit-2"));
  expect(miss.error).toContain("closest");

  const seededResponse = await answerOf(await at("canvas", [id]));
  // SAFETY: canvas answers artboards, connections and the open list.
  const seeded = seededResponse.value as { artboards: { id: string }[] };

  // Agent projects start blank: the one empty page, nothing else.
  expect(seeded.artboards.map((artboard) => artboard.id)).toEqual(["page"]);

  const drawn = await answerOf(
    await at(
      "update",
      [id, [{ file: "a.tsx", height: 100, id: "a", op: "add", width: 100 }]],
      "update-1",
    ),
  );

  expect(drawn).toEqual({ value: { artboards: seeded.artboards.length + 1 } });

  const lengthened = await answerOf(
    await at("update", [id, [{ duration: 3000, id: "a", op: "set" }]], "set-1"),
  );

  expect(lengthened).toEqual({ value: { artboards: seeded.artboards.length + 1 } });

  const both = await answerOf(
    await at("update", [id, [{ duration: 1, id: "a", op: "set", path: "/a" }]], "set-2"),
  );

  expect(both.error).toContain("not both");

  await at("update", [id, [{ id: "a", op: "set", path: "/a" }]], "set-3");
  const paged = await answerOf(await at("canvas", [id]));

  // SAFETY: canvas answers artboards with their optional fields.
  const board = paged.value as { artboards: { id: string; path?: string; duration?: number }[] };
  const retimed = board.artboards.find((artboard) => artboard.id === "a");

  expect(retimed).toMatchObject({ path: "/a" });
  expect(retimed?.duration).toBeUndefined();

  const seenResponse = await at("canvas", [id]);
  const seenAnswer = await answerOf(seenResponse);

  // SAFETY: canvas answers artboards, connections and the open list.
  const seen = seenAnswer.value as {
    artboards: { id: string }[];
    connections: unknown[];
    open: unknown[];
  };

  expect(seen.artboards.map((artboard) => artboard.id)).toContain("a");
  // The agent's own edits join the presence, like a tab's would.
  expect(seen.open).toEqual([{ artboard: "a", author: "agent" }]);

  const names = await answerOf(await at("files", [id]));
  // SAFETY: files answers the project's sorted file list.
  const fileList = (names.value ?? []) as string[];
  expect(fileList).toContain("a.tsx");
  expect(fileList.length).toBeGreaterThan(1);
  expect(fileList).toEqual(fileList.toSorted());

  // No editor tab is open on this project: the screenshot says so.
  const shot = await answerOf(await at("screenshot", [id]));
  expect(shot.error).toContain("No editor tab");

  // Another account's project answers unknown, like a missing one.
  const foreign = await answerOf(
    await call({ account_id: "a2", args: [id], key: "foreign-1", name: "canvas" }),
  );

  expect(foreign).toEqual({ error: `unknown project ${id}` });

  const malformed = await answerOf(
    await call({ account_id: "a1", args: ["-agent-limits-"], key: "limits-1", name: "canvas" }),
  );

  expect(malformed).toEqual({ error: "unknown project -agent-limits-" });
});

test("the documented example runs against a blank project", async () => {
  const created = await call({
    account_id: "a1",
    args: ["landing"],
    key: "doc-create",
    name: "createProject",
  });

  expect(created.status).toBe(200);

  const createdAnswer = await answerOf(created);

  // SAFETY: createProject answers the new project's id and name.
  const project = createdAnswer.value as { id: string; name: string };

  const { id } = project;

  const written = await call({
    account_id: "a1",
    args: [id, "hero.tsx", "export default function Hero() { return <h1>Hello</h1>; }\n"],
    key: "doc-write",
    name: "write",
  });

  expect(await answerOf(written)).toEqual({ value: { file: "hero.tsx" } });

  const updated = await call({
    account_id: "a1",
    args: [
      id,
      [{ file: "hero.tsx", height: 800, id: "hero", op: "add", path: "/hero", width: 1280 }],
    ],
    key: "doc-add",
    name: "update",
  });

  expect(await answerOf(updated)).toEqual({ value: { artboards: 2 } });

  const seen = await call({ account_id: "a1", args: [id], key: "doc-canvas", name: "canvas" });

  const seenAnswer = await answerOf(seen);

  // SAFETY: canvas answers artboards with their optional fields.
  const canvas = seenAnswer.value as { artboards: { id: string; path?: string }[] };

  expect(canvas.artboards.map((artboard) => artboard.id).toSorted()).toEqual(["hero", "page"]);
});

test("every write honors its key, even raced", async () => {
  // Two creates racing on one key: one project, both callers its id.
  const [first, second] = await Promise.all([
    call({ account_id: "a1", args: ["Keyed"], key: "race-key", name: "createProject" }),
    call({ account_id: "a1", args: ["Other name"], key: "race-key", name: "createProject" }),
  ]);

  expect(first.status).toBe(200);
  expect(second.status).toBe(200);

  const firstAnswer = await answerOf(first);
  const secondAnswer = await answerOf(second);
  // SAFETY: createProject answers the new project's id and name.
  const firstId = firstAnswer.value as { id: string; name: string };
  // SAFETY: createProject answers the new project's id and name.
  const secondId = secondAnswer.value as { id: string; name: string };

  expect(firstId).toEqual(secondId);

  const listedAnswer = await answerOf(
    await call({ account_id: "a1", args: [], key: "race-list", name: "projects" }),
  );

  // SAFETY: projects answers the id list.
  const listed = listedAnswer.value as { id: string }[];

  expect(listed.filter((entry) => entry.id === firstId.id)).toHaveLength(1);

  const at = (name: string, args: JsonValue, key: string): Promise<Response> =>
    call({ account_id: "a1", args, key, name });

  // Write, edit and update replay the first answer instead of applying twice.
  const written = await answerOf(await at("write", [firstId.id, "k.txt", "one\n"], "write-key"));
  expect(written).toEqual({ value: { file: "k.txt" } });

  const rewritten = await answerOf(await at("write", [firstId.id, "k.txt", "one\n"], "write-key"));
  expect(rewritten).toEqual({ value: { file: "k.txt" } });
  expect(await answerOf(await at("read", [firstId.id, "k.txt"], "read-1"))).toEqual({
    value: "one\n",
  });

  const edited = await answerOf(
    await at("edit", [firstId.id, "k.txt", "one\n", "two\n"], "edit-key"),
  );

  expect(edited).toEqual({ value: { file: "k.txt" } });

  const reedited = await answerOf(
    await at("edit", [firstId.id, "k.txt", "one\n", "two\n"], "edit-key"),
  );

  expect(reedited).toEqual({ value: { file: "k.txt" } });
  expect(await answerOf(await at("read", [firstId.id, "k.txt"], "read-2"))).toEqual({
    value: "two\n",
  });

  const added = await answerOf(
    await at(
      "update",
      [firstId.id, [{ file: "k.txt", height: 100, id: "k", op: "add", width: 100, x: 0, y: 0 }]],
      "update-key",
    ),
  );

  expect(added).toEqual({ value: { artboards: 2 } });

  const readded = await answerOf(
    await at(
      "update",
      [firstId.id, [{ file: "k.txt", height: 100, id: "k", op: "add", width: 100, x: 0, y: 0 }]],
      "update-key",
    ),
  );

  expect(readded).toEqual(added);
});

test("artboard hosts never reach the endpoint", async () => {
  // A real HTTP request keeps its Host: the middleware 404s every
  // non-frame path on pool hostnames before the route runs.
  const { port } = new URL(base);

  const answer = await fetch(`http://s01--artboard.localhost:${port}/agent`, {
    body: JSON.stringify({ account_id: "a1", args: [], key: "k", name: "projects" }),
    headers: { authorization: `Bearer ${SECRET}`, "content-type": "application/json" },
    method: "POST",
  });

  expect(answer.status).toBe(404);
});

test("GET names the method", async () => {
  const answer = await fetch(`${base}/agent`);

  expect(answer.status).toBe(405);
});

test("an edit that stops parsing refuses with the reason and leaves the file", async () => {
  const created = await call({
    account_id: "a1",
    args: ["Parse"],
    key: "parse-1",
    name: "createProject",
  });

  const createdAnswer = await answerOf(created);
  // SAFETY: createProject answers the new project's id and name.
  const { id } = createdAnswer.value as { id: string };

  const at = (name: string, args: JsonValue, key: string): Promise<Response> =>
    call({ account_id: "a1", args, key, name });

  const before = "export default function P() { return <main><h1>Hi</h1></main>; }\n";

  expect(await answerOf(await at("write", [id, "p.tsx", before], "parse-write"))).toEqual({
    value: { file: "p.tsx" },
  });

  const broken = await at("edit", [id, "p.tsx", "return <main>", "return (("], "parse-edit");

  expect(broken.status).toBe(200);

  const answer = await answerOf(broken);

  expect(answer.error ?? "").toContain("p.tsx");
  expect(await answerOf(await at("read", [id, "p.tsx"], "parse-read"))).toEqual({ value: before });
});

test("a ghost artboard refuses the batch instead of failing it", async () => {
  const created = await call({
    account_id: "a1",
    args: ["Ghost"],
    key: "ghost-1",
    name: "createProject",
  });

  const createdAnswer = await answerOf(created);
  // SAFETY: createProject answers the new project's id and name.
  const { id } = createdAnswer.value as { id: string };

  const badBatch = await call({
    account_id: "a1",
    args: [id, [{ id: "ghost", op: "move", x: 1, y: 1 }]],
    key: "ghost-batch",
    name: "update",
  });

  expect(badBatch.status).toBe(200);
  expect("error" in (await answerOf(badBatch))).toBe(true);
});

test("writing an existing file refuses with the closest current text", async () => {
  const created = await call({
    account_id: "a1",
    args: ["Exists"],
    key: "exists-1",
    name: "createProject",
  });

  const createdAnswer = await answerOf(created);
  // SAFETY: createProject answers the new project's id and name.
  const { id } = createdAnswer.value as { id: string };

  const at = (name: string, args: JsonValue, key: string): Promise<Response> =>
    call({ account_id: "a1", args, key, name });

  const current = "export default function E() { return <main><h1>Kept</h1></main>; }\n";

  expect(await answerOf(await at("write", [id, "e.tsx", current], "exists-write"))).toEqual({
    value: { file: "e.tsx" },
  });

  const again = await at(
    "write",
    [id, "e.tsx", "export default function E() { return null; }\n"],
    "exists-again",
  );

  expect(again.status).toBe(200);

  const answer = await answerOf(again);

  expect(answer.error ?? "").toContain("already exists");
  expect(answer.error ?? "").toContain("Kept");
});

test("a D1 failure inside a call is a 503 with a log line, safe to retry", async () => {
  // Sabotage the projects table: reads still route, but the create's
  // insert fails inside the operation.
  interface TestD1 {
    readonly exec: (sql: string) => Promise<{ readonly count: number; readonly duration: number }>;
  }

  // SAFETY: the test app exposes its worker env, D1 binding included.
  const { DB: db } = app.env as { readonly DB: TestD1 };

  await db.exec(
    "CREATE TRIGGER block_agent_insert BEFORE INSERT ON projects BEGIN SELECT RAISE(ABORT, 'injected d1 failure'); END",
  );

  const failed = await call({
    account_id: "a1",
    args: ["Down"],
    key: "down-1",
    name: "createProject",
  });

  expect(failed.status).toBe(503);
  expect(await answerOf(failed)).toEqual({
    error: "the agent call failed, retry it with the same key",
  });
  expect(app.logs.some((entry) => entry.message.includes("agent call createProject failed"))).toBe(
    true,
  );
});
