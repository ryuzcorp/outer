/**
 * Projects through the token path: create seeds the room once, rename
 * and delete honor ownership, and deleting again finishes an interrupted
 * deletion. The live room itself is faked; the preview suites prove the
 * wiring. Outer is a per-test stub: two tokens prove, everything else
 * does not.
 */
import type { JsonValue } from "areia/live";
import { Schema } from "effect";
import { afterEach, beforeEach, expect, test } from "vite-plus/test";

import { isProjectId } from "../server/accounts.ts";
import type { StudioEnv } from "../server/auth.ts";
import type { MediaBucket } from "../server/media.ts";
import { tokenCookie } from "../server/auth.ts";
import { authorizeRoom } from "../server/room-auth.ts";
import {
  createProject,
  deleteProject,
  homeProps,
  projectPageResponse,
  renameProject,
} from "../server/projects.ts";
import type { HomeProps, ProjectSeed, ProjectStart } from "../server/projects.ts";
import { clearTokenCache } from "../server/studio-token.ts";
import { buryProject, isBuried } from "../server/live/durable.ts";
import type { KeyStore } from "../server/live/durable.ts";
import { fakeStore } from "./fake-store.ts";
import type { FakeStore } from "./fake-store.ts";

const ORIGIN = "https://studio.test";
const env: StudioEnv = { OUTER_URL: "https://outer.test", STUDIO_ORIGIN: ORIGIN };

/** Outer's answers by token: the stub proves these two, nothing else. */
interface TokenAccount {
  readonly accountId: string;
  readonly displayName: string;
}

const tokenAccounts = new Map<string, TokenAccount>([
  ["token-acct-1", { accountId: "acct-1", displayName: "Ada" }],
  ["token-acct-9", { accountId: "acct-9", displayName: "Bo" }],
]);

let outerDown = false;
const realFetch = globalThis.fetch;

beforeEach(() => {
  clearTokenCache();
  outerDown = false;
  // SAFETY: the stub only answers the account endpoint; every other
  // request rides the real fetch untouched.
  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    if (String(input).endsWith("/oauth/account")) {
      if (outerDown) {
        return Response.json({ error: "down" }, { status: 500 });
      }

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

const CreatedBody = Schema.Struct({
  id: Schema.String,
  name: Schema.String,
  updatedAt: Schema.Number,
});

const decodeCreated = Schema.decodeUnknownSync(CreatedBody);

const createdOf = async (response: Response): Promise<{ id: string; name: string }> =>
  decodeCreated(await response.json());

const post = (store: FakeStore, cookie: string, name: JsonValue): Promise<Response> =>
  postBody(store, cookie, { name });

const postBody = (store: FakeStore, cookie: string, body: JsonValue): Promise<Response> =>
  createProject(
    new Request("http://studio.test/studio/projects", {
      body: JSON.stringify(body),
      headers: { "Content-Type": "application/json", cookie },
      method: "POST",
    }),
    env,
    store,
    () => ({ seed: () => Promise.resolve() }),
  );

test("creating a project stores the row and seeds the room once", async () => {
  const store = fakeStore();
  const seeded: string[] = [];
  const cookie = signed();

  const answer = await createProject(
    new Request("http://studio.test/studio/projects", {
      body: JSON.stringify({ name: "My Site" }),
      headers: { "Content-Type": "application/json", cookie },
      method: "POST",
    }),
    env,
    store,
    () => ({
      seed: (id) => {
        seeded.push(id);

        return Promise.resolve();
      },
    }),
  );

  expect(answer.status).toBe(201);

  const created = await createdOf(answer);
  expect(created.name).toBe("My Site");
  expect(created.id).toMatch(/^[a-z0-9]{16}$/u);
  expect(seeded).toEqual([created.id]);
  expect(store.projects.get(created.id)?.accountId).toBe("acct-1");
});

test("creating starts blank unless the body names the example", async () => {
  const store = fakeStore();
  const cookie = signed();
  const seeded: { id: string; start: ProjectStart }[] = [];

  const seedFrom = (start: ProjectStart): ProjectSeed => ({
    seed: (id) => {
      seeded.push({ id, start });

      return Promise.resolve();
    },
  });

  const blanked = await createProject(
    new Request("http://studio.test/studio/projects", {
      body: JSON.stringify({ name: "Blank" }),
      headers: { "Content-Type": "application/json", cookie },
      method: "POST",
    }),
    env,
    store,
    seedFrom,
  );

  expect(blanked.status).toBe(201);

  const blankedCreated = await createdOf(blanked);
  expect(seeded).toEqual([{ id: blankedCreated.id, start: "blank" }]);

  const sampled = await createProject(
    new Request("http://studio.test/studio/projects", {
      body: JSON.stringify({ name: "Sampled", start: "example" }),
      headers: { "Content-Type": "application/json", cookie },
      method: "POST",
    }),
    env,
    store,
    seedFrom,
  );

  expect(sampled.status).toBe(201);

  const sampledCreated = await createdOf(sampled);
  expect(seeded[1]).toEqual({ id: sampledCreated.id, start: "example" });
});

test("creating refuses an unknown start", async () => {
  const store = fakeStore();
  const cookie = signed();

  const refused = await Promise.all(
    ["sample", "Sample", "", 42, null].map(async (start) => {
      const answer = await postBody(store, cookie, { name: "x", start });

      return { body: await answer.json(), status: answer.status };
    }),
  );

  for (const { body, status } of refused) {
    expect(status).toBe(400);
    expect(body).toEqual({ error: 'start must be "blank" or "example"' });
  }
});

test("creating refuses strangers, bad names, and the 101st project", async () => {
  const store = fakeStore();
  const cookie = signed();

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

test("Outer trouble creating answers 503 and keeps the browser signed in", async () => {
  const store = fakeStore();
  const cookie = signed();

  outerDown = true;

  const answer = await post(store, cookie, "unreachable");

  expect(answer.status).toBe(503);

  // SAFETY: the route above answers `{ error }` JSON on every refusal, and
  // this test only reads that one field.
  const refusal = (await answer.json()) as { error?: unknown };
  expect(refusal).toEqual({ error: "Outer is not reachable right now." });
});

test("renaming answers like unknown for another account's project", async () => {
  const store = fakeStore();
  const mine = signed("acct-1");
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

  const foreign = await rename(signed("acct-9"), "after");
  expect(foreign.status).toBe(404);

  const missing = await rename(mine, "after", "missing-missing-00");
  expect(missing.status).toBe(404);

  // Malformed ids 404 before the store is read: the limits room is not an
  // address, and neither is a well-formed id nobody owns.
  const limits = await rename(mine, "after", "-agent-limits-");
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
  const mine = signed("acct-1");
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
    () => rooms,
  );

  const created = await createdOf(made);

  // Media is always bound: an empty stub bucket, nothing stored under it.
  const bucket: MediaBucket = {
    delete: () => Promise.resolve(),
    get: () => Promise.resolve(null),
    list: () => Promise.resolve({ objects: [], truncated: false }),
    put: () => Promise.resolve(),
  };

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

  const stranger = await remove("", created.id);
  expect(stranger.status).toBe(401);

  const foreign = await remove(signed("acct-9"), created.id);
  expect(foreign.status).toBe(404);
  expect(wiped).toEqual([]);

  const done = await remove(mine, created.id);
  expect(done.status).toBe(200);
  expect(store.projects.has(created.id)).toBe(false);
  expect(wiped).toEqual([created.id]);

  // Malformed ids 404 before the room is touched: no destroy runs.
  const malformed = await remove(mine, "-agent-limits-");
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

test("the home props send signed-out browsers to sign-in and list to members", async () => {
  const store = fakeStore();
  const bare = new Request("http://studio.test/");

  // No valid token: straight to the sign-in trip, keeping where to land.
  const redirect = await homeProps(bare, env, store, ORIGIN);

  expect(redirect).toBeInstanceOf(Response);

  if (redirect instanceof Response) {
    expect(redirect.status).toBe(302);
    expect(redirect.headers.get("location")).toBe("/auth/sign-in?next=%2F");
  }

  const cookie = signed();
  await post(store, cookie, "listed");

  const home = await homeProps(
    new Request("http://studio.test/", { headers: { cookie } }),
    env,
    store,
    ORIGIN,
  );

  expect(home).not.toBeInstanceOf(Response);

  // SAFETY: narrowed above: a non-Response homeProps answer is the props.
  const props = home as HomeProps;
  expect(props.account.displayName).toBe("Ada");
  expect(props.projects.map((project) => project.name)).toEqual(["listed"]);
});

test("a project page opens only for its owner", async () => {
  const store = fakeStore();
  const mine = signed("acct-1");
  const made = await post(store, mine, "mine");
  const created = await createdOf(made);

  const page = async (cookie: string, id: string): Promise<Response | null> => {
    const answer = await projectPageResponse(
      new Request(`http://studio.test/p/${id}`, { headers: { cookie } }),
      env,
      store,
      id,
      ORIGIN,
    );

    return answer instanceof Response ? answer : null;
  };

  const signedOut = await page("", created.id);
  expect(signedOut?.status).toBe(302);
  expect(signedOut?.headers.get("location")).toContain("/auth/sign-in?next=");

  expect(await page(mine, "missing-missing-00")).not.toBe(null);
  expect(await page(mine, "-agent-limits-")).not.toBe(null);
  expect(await page(mine, "0123456789abcdef")).not.toBe(null);
  expect(await page(signed("acct-9"), created.id)).not.toBe(null);

  // Only the owner's own page opens: the record comes back.
  expect(await page(mine, created.id)).toBe(null);
});

test("the upgrade answers 404 for a malformed id, 401 for an unknown one", async () => {
  const store = fakeStore();
  const mine = signed("acct-1");

  const upgrade = (id: string): Promise<{ grant?: object; refusal?: { status: number } }> =>
    authorizeRoom(
      store,
      env,
      new Request(`http://studio.test/studio/live/${id}`, {
        headers: { cookie: mine, origin: ORIGIN },
      }),
      id,
    );

  expect(isProjectId("-agent-limits-")).toBe(false);
  expect(await upgrade("-agent-limits-")).toEqual({ refusal: { status: 404 } });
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
