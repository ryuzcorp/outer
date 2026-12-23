/**
 * Outer's agent endpoint against a built worker: the secret gates every
 * call, malformed calls are 400, unknown projects answer unknown, and
 * the nine calls run against a real room. Per-account call counting is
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

  const wrong = await call({ account_id: "a1", args: [], key: "k", name: "projects" }, "wrong");
  expect(wrong.status).toBe(401);
});

test("malformed calls are 400, unknown names too", async () => {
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

  const drawn = await answerOf(
    await at(
      "update",
      [id, [{ file: "a.tsx", height: 100, id: "a", op: "add", width: 100 }]],
      "update-1",
    ),
  );

  expect(drawn).toEqual({ value: { artboards: seeded.artboards.length + 1 } });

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
