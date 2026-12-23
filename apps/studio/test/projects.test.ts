/**
 * Projects through the session path: create seeds the room once, rename
 * and delete honor ownership, and deleting again finishes an interrupted
 * deletion. The room itself is faked; the preview suites prove the wiring.
 */
import type { JsonValue } from "areia/live";
import { Schema } from "effect";
import { expect, test } from "vite-plus/test";

import { isProjectId, mintSession } from "../server/accounts.ts";
import { sessionCookie } from "../server/auth.ts";
import type { StudioEnv } from "../server/auth.ts";
import { authorizeRoom } from "../server/room-auth.ts";
import {
  createProject,
  deleteProject,
  homeProps,
  projectPageAllowed,
  renameProject,
} from "../server/projects.ts";
import { buryProject, isBuried } from "../server/live/durable.ts";
import type { KeyStore } from "../server/live/durable.ts";
import { fakeStore } from "./fake-store.ts";
import type { FakeStore } from "./fake-store.ts";

const ORIGIN = "https://studio.test";
const env: StudioEnv = { STUDIO_ACCOUNTS: "*", STUDIO_ORIGIN: ORIGIN };

const signed = async (store: FakeStore, account = "acct-1"): Promise<string> => {
  const id = await mintSession(store, account, "Ada");

  // Like a browser: the pair the real `Set-Cookie` bakes for this origin.
  return sessionCookie(ORIGIN, id).split(";")[0] ?? "";
};

const CreatedBody = Schema.Struct({
  id: Schema.String,
  name: Schema.String,
  updatedAt: Schema.Number,
});

const decodeCreated = Schema.decodeUnknownSync(CreatedBody);

const createdOf = async (response: Response): Promise<{ id: string; name: string }> =>
  decodeCreated(await response.json());

const post = (store: FakeStore, cookie: string, name: JsonValue): Promise<Response> =>
  createProject(
    new Request("http://studio.test/studio/projects", {
      body: JSON.stringify({ name }),
      headers: { "Content-Type": "application/json", cookie },
      method: "POST",
    }),
    env,
    store,
    { seed: () => Promise.resolve() },
  );

test("creating a project stores the row and seeds the room once", async () => {
  const store = fakeStore();
  const seeded: string[] = [];
  const cookie = await signed(store);

  const answer = await createProject(
    new Request("http://studio.test/studio/projects", {
      body: JSON.stringify({ name: "My Site" }),
      headers: { "Content-Type": "application/json", cookie },
      method: "POST",
    }),
    env,
    store,
    {
      seed: (id) => {
        seeded.push(id);

        return Promise.resolve();
      },
    },
  );

  expect(answer.status).toBe(201);

  const created = await createdOf(answer);
  expect(created.name).toBe("My Site");
  expect(created.id).toMatch(/^[a-z0-9]{16}$/u);
  expect(seeded).toEqual([created.id]);
  expect(store.projects.get(created.id)?.accountId).toBe("acct-1");
});

test("creating refuses strangers, bad names, and the 101st project", async () => {
  const store = fakeStore();
  const cookie = await signed(store);

  const stranger = await post(store, "", "x");
  expect(stranger.status).toBe(401);

  const bad = ["", "a".repeat(81), 42, null] as const;
  const refused = await Promise.all(bad.map((name) => post(store, cookie, name)));
  expect(refused.map((response) => response.status)).toEqual([400, 400, 400, 400]);

  const rows = Array.from({ length: 100 }, (_, n) => ({
    accountId: "acct-1",
    createdAt: n,
    id: `id${String(n).padStart(14, "0")}`,
    name: `p${n}`,
    updatedAt: n,
  }));

  await Promise.all(rows.map((row) => store.insertProjectCapped(row)));

  const capped = await post(store, cookie, "one too many");
  expect(capped.status).toBe(403);

  // SAFETY: the route above answers `{ error }` JSON on every refusal, and
  // this test only reads that one field.
  const refusal = (await capped.json()) as { error?: unknown };
  expect(refusal).toEqual({ error: "at most 100 projects per account" });
});

test("renaming answers like unknown for another account's project", async () => {
  const store = fakeStore();
  const mine = await signed(store, "acct-1");
  const made = await post(store, mine, "before");
  const created = await createdOf(made);

  const rename = (cookie: string, name: JsonValue, id = created.id): Promise<Response> =>
    renameProject(
      new Request(`http://studio.test/studio/projects/${id}`, {
        body: JSON.stringify({ name }),
        headers: { "Content-Type": "application/json", cookie },
        method: "PATCH",
      }),
      env,
      store,
      id,
    );

  const stranger = await rename("", "x");
  expect(stranger.status).toBe(401);

  const nameless = await rename(mine, "");
  expect(nameless.status).toBe(400);

  const foreign = await rename(await signed(store, "acct-9"), "after");
  expect(foreign.status).toBe(404);

  const missing = await rename(mine, "after", "missing-missing-00");
  expect(missing.status).toBe(404);

  // Malformed ids 404 before the store is read: the limits room is not an
  // address, and neither is a well-formed id nobody owns.
  const limits = await rename(mine, "after", "-mcp-limits-");
  expect(limits.status).toBe(404);

  const unowned = await rename(mine, "after", "0123456789abcdef");
  expect(unowned.status).toBe(404);

  const answer = await rename(mine, "after");
  expect(answer.status).toBe(200);

  const renamed = await createdOf(answer);
  expect(renamed.name).toBe("after");
});

test("deleting removes the row then the room, and again finishes the job", async () => {
  const store = fakeStore();
  const mine = await signed(store, "acct-1");
  const wiped: string[] = [];
  const liveRooms = new Set<string>(["ghostroom0000000"]);

  const rooms = {
    destroy: (id: string): Promise<boolean> => {
      wiped.push(id);

      return Promise.resolve(liveRooms.delete(id));
    },
    seed: (id: string): Promise<void> => {
      liveRooms.add(id);

      return Promise.resolve();
    },
  };

  const made = await createProject(
    new Request("http://studio.test/studio/projects", {
      body: JSON.stringify({ name: "doomed" }),
      headers: { "Content-Type": "application/json", cookie: mine },
      method: "POST",
    }),
    env,
    store,
    rooms,
  );

  const created = await createdOf(made);

  const remove = (cookie: string, id: string): Promise<Response> =>
    deleteProject(
      new Request(`http://studio.test/studio/projects/${id}`, {
        headers: { cookie },
        method: "DELETE",
      }),
      env,
      store,
      rooms,
      id,
    );

  const stranger = await remove("", created.id);
  expect(stranger.status).toBe(401);

  const foreign = await remove(await signed(store, "acct-9"), created.id);
  expect(foreign.status).toBe(404);
  expect(wiped).toEqual([]);

  const done = await remove(mine, created.id);
  expect(done.status).toBe(200);
  expect(store.projects.has(created.id)).toBe(false);
  expect(wiped).toEqual([created.id]);

  // Malformed ids 404 before the room is touched: no destroy runs.
  const malformed = await remove(mine, "-mcp-limits-");
  expect(malformed.status).toBe(404);
  expect(wiped).toEqual([created.id]);

  // The row is gone but room storage remains: deleting again completes it.
  const resumed = await remove(mine, "ghostroom0000000");
  expect(resumed.status).toBe(200);
  expect(wiped).toEqual([created.id, "ghostroom0000000"]);

  // Neither row nor room: 404, for garbage and for well-formed unknown ids.
  const unknown = await remove(mine, "nope-nope-nope-00");
  expect(unknown.status).toBe(404);

  // A well-formed id nobody owns still consults the room — an interrupted
  // deletion may have left storage behind — but nothing was there.
  const unowned = await remove(mine, "0123456789abcdef");
  expect(unowned.status).toBe(404);
  expect(wiped).toEqual([created.id, "ghostroom0000000", "0123456789abcdef"]);
});

test("the home props sign out to nobody and list to members", async () => {
  const store = fakeStore();
  const bare = new Request("http://studio.test/");

  expect(await homeProps(bare, env, store, ORIGIN)).toEqual({ account: null, projects: [] });
  expect(await homeProps(bare, { STUDIO_ACCOUNTS: "other" }, store, ORIGIN)).toEqual({
    account: null,
    projects: [],
  });

  const cookie = await signed(store);
  await post(store, cookie, "listed");

  const home = await homeProps(
    new Request("http://studio.test/", { headers: { cookie } }),
    env,
    store,
    ORIGIN,
  );

  expect(home.account?.displayName).toBe("Ada");
  expect(home.projects.map((project) => project.name)).toEqual(["listed"]);
});

test("a project page opens only for its owner", async () => {
  const store = fakeStore();
  const mine = await signed(store, "acct-1");
  const made = await post(store, mine, "mine");
  const created = await createdOf(made);

  const page = (cookie: string, id: string): Promise<boolean> =>
    projectPageAllowed(
      new Request(`http://studio.test/p/${id}`, { headers: { cookie } }),
      env,
      store,
      id,
      ORIGIN,
    );

  expect(await page("", created.id)).toBe(false);
  expect(await page(mine, "missing-missing-00")).toBe(false);
  expect(await page(mine, "-mcp-limits-")).toBe(false);
  expect(await page(mine, "0123456789abcdef")).toBe(false);
  expect(await page(await signed(store, "acct-9"), created.id)).toBe(false);
  expect(await page(mine, created.id)).toBe(true);
});

test("the upgrade answers 404 for a malformed id, 401 for an unknown one", async () => {
  const store = fakeStore();
  const mine = await signed(store, "acct-1");

  const upgrade = (id: string): Promise<{ grant?: object; refusal?: { status: number } }> =>
    authorizeRoom(
      store,
      env,
      new Request(`http://studio.test/studio/live/${id}`, {
        headers: { cookie: mine, origin: ORIGIN },
      }),
      id,
    );

  expect(isProjectId("-mcp-limits-")).toBe(false);
  expect(await upgrade("-mcp-limits-")).toEqual({ refusal: { status: 404 } });
  expect(await upgrade("0123456789abcdef")).toEqual({ refusal: { status: 401 } });
});

test("burying a project wipes its keys but keeps the tombstone", async () => {
  const kept = new Map<string, string>([
    ["live:other:snap", "{}"],
    ["unrelated", "{}"],
  ]);

  const keys: KeyStore = {
    delete: (key) => {
      kept.delete(key);

      return Promise.resolve();
    },
    get: (key) => {
      const found = kept.get(key);

      return Promise.resolve(found === undefined ? null : JSON.parse(found));
    },
    list: (prefix) => Promise.resolve([...kept.keys()].filter((key) => key.startsWith(prefix))),
    put: (key, value) => {
      kept.set(key, JSON.stringify(value));

      return Promise.resolve();
    },
  };

  await keys.put("live:gone:a", "1");
  await keys.put("live:gone:b", "2");

  expect(await buryProject(keys, "gone")).toBe(true);
  expect([...kept.keys()].toSorted()).toEqual([
    "live:other:snap",
    "live:tombstone:gone",
    "unrelated",
  ]);
  expect(await isBuried(keys, "gone")).toBe(true);
  expect(await isBuried(keys, "other")).toBe(false);

  // A repeated delete finds no keys but keeps the marker standing.
  expect(await buryProject(keys, "gone")).toBe(false);
  expect(await isBuried(keys, "gone")).toBe(true);
});
