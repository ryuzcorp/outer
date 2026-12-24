import { readFile } from "node:fs/promises";

import {
  LiveError,
  decodeUpdate,
  diffToEdits,
  encodeUpdate,
  parseClient,
  parseServer,
  readManifest,
} from "areia/live";
import { compileEntries } from "areia/compiler";
import { findText, newArtboardSource, setStyles, writeText } from "areia/source";
import type { JsonValue, ServerMessage, TransactionOrigin } from "areia/live";
import { afterEach, beforeEach, expect, test } from "vite-plus/test";
import * as Y from "yjs";

import { readJsonBody } from "../server/live/body.ts";
import { updateCost, ProjectGates } from "../server/live/budgets.ts";
import { StudioClient } from "areia/live";
import { authorizeRoom, proveRoomSession } from "../server/room-auth.ts";
import type { StudioEnv } from "../server/auth.ts";
import { fakeStore } from "./fake-store.ts";
import type { FakeStore } from "./fake-store.ts";
import { DurableStore } from "../server/live/durable.ts";
import type { KeyStore, StoredValue } from "../server/live/durable.ts";
import { RateLimiter } from "../server/live/limits.ts";
import { handleAgent } from "../server/agent.ts";
import type { AgentAnswer, AgentNet } from "../server/agent.ts";
import type { AgentRefusal } from "../server/live/room-actions.ts";
import { refusalOf } from "../server/live/room-actions.ts";
import { clearTokenCache } from "../server/studio-token.ts";
import { MemoryStore } from "../server/live/memory-store.ts";
import { LivePool } from "../server/live/pool.ts";
import {
  ConnectionRates,
  announce,
  hears,
  isSessionMark,
  joined,
  left,
  onMessage,
} from "../server/live/room.ts";
import type { AudiencePeer, RoomSender, SessionMark } from "../server/live/room.ts";
import type { StoredDocument } from "../server/live/store.ts";
import { Sim, installFakes } from "./live-chaos-harness.ts";

/**
 * Integration tests for the Yjs live room: validation, persist-before-
 * broadcast, restart replay, idempotent agent retries, and the MCP tools.
 * The chaos harness covers convergence under a hostile network; these pin
 * the room's own contracts.
 */

const mark = (over?: Partial<SessionMark>): SessionMark => ({
  accountId: "a1",
  alive: true,
  downSince: null,
  lastCheck: 1,
  name: "Ada",
  token: "token-a1",
  ...over,
});

test("only live token sockets hear, and marks carry the token", () => {
  // A live mark hears; a cut-off one, a half-shaped object and the
  // mark-less do not.
  expect(hears(mark())).toBe(true);
  expect(hears(mark({ alive: false }))).toBe(false);
  expect(hears({ at: 1 })).toBe(false);
  expect(hears(undefined)).toBe(false);
  expect(isSessionMark(mark())).toBe(true);
  expect(isSessionMark(mark({ alive: false }))).toBe(true);
  expect(isSessionMark({ at: 1 })).toBe(false);
  expect(isSessionMark(undefined)).toBe(false);
});

/**
 * Outer as this file's tests see it: two tokens the account endpoint
 * proves, everything else 401. Revocations and outages flip per test;
 * the verifier cache is cleared between tests so each starts unproved.
 */
/** Outer's answers by token: the stub proves these two, nothing else. */
interface TokenAccount {
  readonly accountId: string;
  readonly displayName: string;
}

const tokenAccounts = new Map<string, TokenAccount>([
  ["token-a1", { accountId: "a1", displayName: "Ada" }],
  ["token-b9", { accountId: "b9", displayName: "Bo" }],
]);

let outerDown = false;
const revokedTokens = new Set<string>();
const realFetch = globalThis.fetch;

beforeEach(() => {
  clearTokenCache();
  outerDown = false;
  revokedTokens.clear();
  // SAFETY: the stub only answers the account endpoint; every other
  // request rides the real fetch untouched.
  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input);

    if (url.endsWith("/oauth/account")) {
      if (outerDown) {
        return Response.json({ error: "down" }, { status: 500 });
      }

      const authorization = new Headers(init?.headers).get("authorization") ?? "";
      const token = authorization.startsWith("Bearer ") ? authorization.slice(7) : "";
      const account = tokenAccounts.get(token);

      if (account === undefined || revokedTokens.has(token)) {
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

/** One upgrade request: the token rides a cookie, the Origin must match. */
const roomReq = (token: string | null, origin: string | null): Request => {
  const headers = new Headers();

  if (token !== null) {
    headers.set("cookie", `studio_session=${JSON.stringify(token)}`);
  }

  if (origin !== null) {
    headers.set("origin", origin);
  }

  return new Request("http://localhost:5250/studio/live", { headers });
};

const studioOrigin = "http://localhost:5250";

/** Two accounts, two projects: Ada's room and Bo's. Tokens prove at Outer. */
const seedRoom = async (): Promise<{ env: StudioEnv; store: FakeStore }> => {
  const store = fakeStore();
  const now = Date.now();

  await store.insertProjectCapped({
    accountId: "a1",
    createdAt: now,
    id: "aaa0000000000001",
    name: "P1",
    updatedAt: now,
  });
  await store.insertProjectCapped({
    accountId: "b9",
    createdAt: now,
    id: "aaa0000000000002",
    name: "P2",
    updatedAt: now,
  });

  return { env: { OUTER_URL: "https://outer.test" }, store };
};

test("the upgrade admits only the project's own signed-in owner", async () => {
  const { env, store } = await seedRoom();

  // Browsers always send an Origin; its absence on a socket open refuses.
  const noOrigin = await authorizeRoom(store, env, roomReq("token-a1", null), "aaa0000000000001");

  expect("refusal" in noOrigin).toBe(true);

  const foreignOrigin = await authorizeRoom(
    store,
    env,
    roomReq("token-a1", "https://evil.test"),
    "aaa0000000000001",
  );

  expect("refusal" in foreignOrigin).toBe(true);

  const noToken = await authorizeRoom(store, env, roomReq(null, studioOrigin), "aaa0000000000001");

  expect("refusal" in noToken).toBe(true);

  if ("refusal" in noToken) {
    expect(noToken.refusal.status).toBe(401);
  }

  const allowed = await authorizeRoom(
    store,
    env,
    roomReq("token-a1", studioOrigin),
    "aaa0000000000001",
  );

  expect("grant" in allowed).toBe(true);

  if ("grant" in allowed) {
    expect(allowed.grant.accountId).toBe("a1");
    expect(allowed.grant.displayName).toBe("Ada");

    // The room trusts only the upgrade's stamp: the proof re-proves the
    // token while the socket is used, and another account's project
    // answers exactly like an unknown one.
    const reproved = await proveRoomSession(store, env, allowed.grant.token, "aaa0000000000001");

    expect(reproved?.accountId).toBe("a1");
    expect(await proveRoomSession(store, env, allowed.grant.token, "aaa0000000000002")).toBe(null);
    expect(await proveRoomSession(store, env, allowed.grant.token, "nope000000000000")).toBe(null);
  }

  // Bo's token is valid but the project is Ada's: her room refuses him.
  const stranger = await authorizeRoom(
    store,
    env,
    roomReq("token-b9", studioOrigin),
    "aaa0000000000001",
  );

  expect("refusal" in stranger).toBe(true);

  // A forged token proves nothing: the proof answers null.
  expect(await proveRoomSession(store, env, "token-forged", "aaa0000000000001")).toBe(null);
});

test("a revoked token loses the room with its next heartbeat", async () => {
  const { env, store } = await seedRoom();

  const first = await authorizeRoom(
    store,
    env,
    roomReq("token-a1", studioOrigin),
    "aaa0000000000001",
  );

  expect("grant" in first).toBe(true);

  // Outer revoked the token after the upgrade: the recheck proves again,
  // so the next heartbeat finds the 401 and the room refuses.
  revokedTokens.add("token-a1");
  clearTokenCache();

  const second = await authorizeRoom(
    store,
    env,
    roomReq("token-a1", studioOrigin),
    "aaa0000000000001",
  );

  expect("refusal" in second).toBe(true);

  if ("refusal" in second) {
    expect(second.refusal.status).toBe(401);
  }
});

test("Outer or database trouble is a 503, never a sign-out", async () => {
  const { env, store } = await seedRoom();

  const down: FakeStore = {
    ...store,
    projectById: () => Promise.reject(new Error("d1 down")),
  };

  const answered = await authorizeRoom(
    down,
    env,
    roomReq("token-a1", studioOrigin),
    "aaa0000000000001",
  );

  expect("refusal" in answered).toBe(true);

  if ("refusal" in answered) {
    expect(answered.refusal.status).toBe(503);
  }

  // Outer unreachable: 503 too. Open sockets keep the last good answer
  // for a bounded grace instead (see the room's recheck); the upgrade,
  // with nothing to keep, refuses at once.
  outerDown = true;
  clearTokenCache();

  const unreachable = await authorizeRoom(
    store,
    env,
    roomReq("token-a1", studioOrigin),
    "aaa0000000000001",
  );

  expect("refusal" in unreachable).toBe(true);

  if ("refusal" in unreachable) {
    expect(unreachable.refusal.status).toBe(503);
  }
});

test("the rate limiter bursts, then throttles, then refills", () => {
  const limiter = new RateLimiter();
  const start = Date.now();
  let allowed = 0;

  for (let i = 0; i < 200; i += 1) {
    if (limiter.take(start)) {
      allowed += 1;
    }
  }

  expect(allowed).toBe(100);

  let refilled = 0;

  for (let i = 0; i < 40; i += 1) {
    if (limiter.take(start + 1000)) {
      refilled += 1;
    }
  }

  expect(refilled).toBe(30);
});

const poolOn = (store: MemoryStore): LivePool => new LivePool((name) => store.fork(name));

const clientUpdate = (file: string, text: string): string => {
  const doc = new Y.Doc();
  doc.getMap("files").set(file, new Y.Text(text));

  return Buffer.from(Y.encodeStateAsUpdate(doc)).toString("base64");
};

test("the pool applies updates and survives a restart", async () => {
  const store = new MemoryStore();
  const pool = poolOn(store);

  const first = await pool.apply("p", clientUpdate("a.txt", "one"));
  expect(first.version).toBe(1);

  // A duplicate delivery merges harmlessly: the text stands.
  await pool.apply("p", clientUpdate("a.txt", "one"));
  const dupProject = await pool.project("p");
  expect(dupProject.file("a.txt")).toBe("one");

  // A restart replays the log over the snapshot.
  await pool.checkpoint("p");
  const reloaded = new LivePool((name) => store.fork(name));
  const reloadedProject = await reloaded.project("p");
  expect(reloadedProject.file("a.txt")).toBe("one");
  expect(reloadedProject.version).toBeGreaterThanOrEqual(1);
});

test("a resend that holds nothing new makes no version and tells nobody else", async () => {
  const store = new MemoryStore();
  const pool = poolOn(store);
  const doc = new Y.Doc();
  const text = new Y.Text("one two");
  doc.getMap("files").set("a.txt", text);
  await pool.apply("p", encodeUpdate(Y.encodeStateAsUpdate(doc)));

  text.delete(0, 4);
  // Relative to its own state this still names the deletion, on every beat.
  const beat = encodeUpdate(Y.encodeStateAsUpdate(doc, Y.encodeStateVector(doc)));
  const deleted = await pool.apply("p", beat);
  expect(deleted.version).toBe(2);
  expect(deleted.project.file("a.txt")).toBe("two");

  const told: ServerMessage[] = [];
  const answered: ServerMessage[] = [];

  const sender: RoomSender = {
    broadcast: (message) => told.push(message),
    close: () => {
      throw new Error("closed");
    },
    send: (message) => answered.push(message),
  };

  for (let index = 0; index < 20; index += 1) {
    // oxlint-disable-next-line no-await-in-loop -- one tab sends in order.
    await onMessage(
      pool,
      new ConnectionRates(),
      "p",
      "tab",
      "Ada",
      { type: "sync.update", update: beat },
      sender,
    );
  }

  expect(told).toEqual([]);
  // The sender still learns that its text is safe.
  expect(answered).toHaveLength(20);
  expect(answered[19]).toEqual({ type: "sync.update", update: beat, version: 2 });

  const reloaded = await poolOn(store).project("p");
  expect(reloaded.version).toBe(2);

  // An update that waits for one it depends on changes nothing yet, and
  // must survive a restart all the same.
  const early = new Y.Doc();
  early.getMap("files").set("b.txt", new Y.Text("b"));
  const before = Y.encodeStateVector(early);
  const base = encodeUpdate(Y.encodeStateAsUpdate(early));
  const file = early.getMap("files").get("b.txt");

  if (!(file instanceof Y.Text)) {
    throw new TypeError("no file");
  }

  file.insert(1, "c");
  await pool.apply("p", encodeUpdate(Y.encodeStateAsUpdate(early, before)));

  const restarted = poolOn(store);
  await restarted.apply("p", base);
  const whole = await restarted.project("p");
  expect(whole.file("b.txt")).toBe("bc");
});

test("an oversize file refuses and the document stands", async () => {
  const pool = poolOn(new MemoryStore());

  let threw = false;

  try {
    await pool.apply("big", clientUpdate("a.txt", "x".repeat(300_000)));
  } catch {
    threw = true;
  }

  expect(threw).toBe(true);
  const bigProject = await pool.project("big");
  expect(bigProject.file("a.txt")).toBe(null);
});

test("a hostile file path refuses and the document stands", async () => {
  const pool = poolOn(new MemoryStore());
  await pool.apply("zip", clientUpdate("ok.txt", "one"));

  for (const hostile of [
    "../evil.ts",
    "back\\slash.ts",
    "__proto__/polluted.ts",
    "CON.txt",
    `invisible${String.fromCodePoint(0x20_2e)}.ts`,
  ]) {
    let threw = false;

    try {
      // oxlint-disable-next-line no-await-in-loop -- each apply must land before the next is attempted.
      await pool.apply("zip", clientUpdate(hostile, "evil"));
    } catch {
      threw = true;
    }

    expect(threw).toBe(true);
  }

  const project = await pool.project("zip");
  expect(project.file("ok.txt")).toBe("one");
  expect(project.file("../evil.ts")).toBe(null);
});

test("a hostile client writing a bad page address or length refuses", async () => {
  const pool = poolOn(new MemoryStore());
  const tab = new Y.Doc();
  const entry = new Y.Map<unknown>();

  for (const [key, value] of Object.entries({
    file: "a.tsx",
    height: 100,
    id: "a",
    name: "A",
    width: 100,
    x: 0,
    y: 0,
  })) {
    entry.set(key, value);
  }

  const artboards = new Y.Array<Y.Map<unknown>>();
  artboards.push([entry]);
  tab.getMap("canvas").set("artboards", artboards);
  const seed = encodeUpdate(Y.encodeStateAsUpdate(tab));

  for (const [key, value] of [
    ["path", "../x"],
    ["path", 7],
    ["path", null],
    ["duration", -1],
    ["duration", "5"],
    ["duration", Number.NaN],
  ] as const) {
    const hostile = new Y.Doc();
    Y.applyUpdate(hostile, Y.encodeStateAsUpdate(tab));
    const before = Y.encodeStateVector(hostile);
    const [copy] = hostile.getMap<Y.Array<Y.Map<unknown>>>("canvas").get("artboards") ?? [];
    copy?.set(key, value);
    const update = encodeUpdate(Y.encodeStateAsUpdate(hostile, before));

    const reason = key === "path" ? "page address" : "duration";
    // A room of its own, so no earlier refusal decides which write wins.
    const room = `${key} ${String(value)}`;

    // oxlint-disable-next-line no-await-in-loop -- each room is seeded before its refusal.
    await pool.apply(room, seed);
    // oxlint-disable-next-line no-await-in-loop -- as above.
    await expect(pool.apply(room, update), room).rejects.toThrow(reason);
    // oxlint-disable-next-line no-await-in-loop -- as above.
    const project = await pool.project(room);
    expect(project.manifest().artboards).toEqual([
      { file: "a.tsx", height: 100, id: "a", name: "A", width: 100, x: 0, y: 0 },
    ]);
  }
});

test("two paths that differ only in case refuse together", async () => {
  const pool = poolOn(new MemoryStore());

  const doc = new Y.Doc();
  doc.getMap("files").set("Card.tsx", new Y.Text("one"));
  doc.getMap("files").set("card.tsx", new Y.Text("two"));

  const code = Buffer.from(Y.encodeStateAsUpdate(doc)).toString("base64");

  let threw = false;

  try {
    await pool.apply("clash", code);
  } catch {
    threw = true;
  }

  expect(threw).toBe(true);
  const project = await pool.project("clash");
  expect(project.snapshot().files).toEqual({});
});

test("an agent file outside the project is refused", async () => {
  const pool = poolOn(new MemoryStore());

  for (const file of ["../evil.ts", "back\\slash.ts", "__proto__/x.ts"]) {
    let threw = false;

    try {
      // oxlint-disable-next-line no-await-in-loop -- each create must land before the next is attempted.
      await pool.agentCreate("agent-path", {
        file,
        key: `seed-${file}`,
        text: "export default 1\n",
      });
    } catch {
      threw = true;
    }

    expect(threw).toBe(true);
  }

  const project = await pool.project("agent-path");
  expect(project.snapshot().files).toEqual({});
});

test("an agent edit that stops parsing is refused", async () => {
  const pool = poolOn(new MemoryStore());
  await pool.agentCreate("code", {
    file: "a.tsx",
    key: "seed",
    text: "export default 1\n",
  });

  let reason = "";

  try {
    await pool.agentText("code", {
      file: "a.tsx",
      key: "bad",
      next: "export default ((",
      old: "export default 1",
    });
  } catch (error) {
    reason = error instanceof Error ? error.message : "";
  }

  expect(reason).toContain("a.tsx");
  const codeProject = await pool.project("code");
  expect(codeProject.file("a.tsx")).toBe("export default 1\n");
});

/** One JSON request body for the cap probes below. */
const jsonRequest = (text: string, headers?: Record<string, string>): Request =>
  new Request("http://localhost/studio/mcp/p", {
    body: text,
    headers: { "content-type": "application/json", ...headers },
    method: "POST",
  });

test("request bodies are capped before parsing", async () => {
  expect(await readJsonBody(jsonRequest('{"a":1}'), 4096)).toEqual({ a: 1 });

  // A declared length past the cap refuses without reading.
  await expect(
    readJsonBody(jsonRequest('{"a":1}', { "content-length": "99999" }), 10),
  ).rejects.toMatchObject({
    status: 413,
  });

  // A lying header does not smuggle a bigger body through the stream.
  await expect(
    readJsonBody(jsonRequest("x".repeat(100), { "content-length": "3" }), 10),
  ).rejects.toMatchObject({ status: 413 });

  // Without JSON content the body refuses as unsupported, before parsing.
  await expect(
    readJsonBody(jsonRequest('{"a":1}', { "content-type": "text/plain" }), 4096),
  ).rejects.toMatchObject({ status: 415 });
  await expect(
    readJsonBody(new Request("http://localhost/x", { body: '{"a":1}', method: "POST" }), 4096),
  ).rejects.toMatchObject({ status: 415 });

  // Not JSON, and no body at all, refuse as bad requests.
  await expect(readJsonBody(jsonRequest("nope"), 4096)).rejects.toMatchObject({
    status: 400,
  });
  await expect(
    readJsonBody(
      new Request("http://localhost/x", {
        body: "",
        headers: { "content-type": "application/json" },
        method: "POST",
      }),
      4096,
    ),
  ).rejects.toMatchObject({
    status: 400,
  });
});

test("one update costs one token plus one per 4 KB", () => {
  expect(updateCost(0)).toBe(1);
  expect(updateCost(4095)).toBe(1);
  expect(updateCost(4096)).toBe(2);
  expect(updateCost(512 * 1024)).toBe(129);
});

test("the project budget throttles many sockets as one room", () => {
  const gates = new ProjectGates();
  const start = Date.now();

  // The burst absorbs a reconnect storm: 512 one-token updates pass.
  let passed = 0;

  for (let i = 0; i < 512; i += 1) {
    if (gates.take("p", 1, start)) {
      passed += 1;
    }
  }

  expect(passed).toBe(512);
  expect(gates.take("p", 1, start)).toBe(false);

  // A second project spends its own budget, unaffected.
  expect(gates.take("other", 1, start)).toBe(true);

  // 129-token hostile messages drain the same bucket: ten seconds refill
  // 640 tokens but the burst caps at 512, so three 129-token messages
  // pass and the fourth is refused.
  let hostile = 0;

  for (let i = 0; i < 10; i += 1) {
    if (gates.take("p", 129, start + 10_000)) {
      hostile += 1;
    }
  }

  expect(hostile).toBe(3);

  // Idle projects are forgotten: the map must not grow on dead rooms.
  const idle = new ProjectGates();
  expect(idle.take("gone", 1, start)).toBe(true);
  expect(idle.size).toBe(1);
  expect(idle.take("other-gone", 1, start + 700_000)).toBe(true);
  expect(idle.size).toBe(1);
});

const liveMark = (name: string): SessionMark => ({
  accountId: "a1",
  alive: true,
  downSince: null,
  lastCheck: 1,
  name,
  token: "token-a1",
});

test("only live session sockets hear the audience", async () => {
  const heard: string[] = [];

  const peer = (id: string, state: SessionMark | undefined, dead = false): AudiencePeer => ({
    close: () => {
      // Nothing closes mid-announce in these unit tests.
    },
    id,
    send: (message) => {
      if (dead) {
        return Promise.reject(new Error("gone"));
      }

      if (message.type === "sync.update") {
        heard.push(id);
      }

      return Promise.resolve();
    },
    state,
  });

  const update = {
    type: "sync.update" as const,
    update: "AAA=",
    version: 1,
  };

  // Live sockets hear, even a dead send that the harness drops; a cut-off
  // mark and the mark-less do not, and the dead socket's failure never
  // reaches anyone else.
  await announce(
    [
      peer("current", liveMark("Ada")),
      peer("dead", liveMark("Bo"), true),
      peer("cut", { ...liveMark("Cy"), alive: false }),
      peer("pending", undefined),
    ],
    update,
  );

  expect(heard).toEqual(["current"]);

  // Excluding one connection spares exactly it.
  await announce([peer("a", liveMark("Ada")), peer("b", liveMark("Bo"))], update, "a");

  expect(heard).toEqual(["current", "b"]);
});

test("project data never leaves through a raw room broadcast", async () => {
  // The route's only path to sockets is the audience function: grep the
  // route source for a raw broadcast and fail the build if one returns.
  const source = await readFile(
    new URL("../routes/studio/live/[project].ws.ts", import.meta.url),
    "utf-8",
  );

  expect(source).not.toMatch(/\.room\.broadcast/u);
  expect(source).toMatch(/announce\(/u);
});

test("two projects sharing one storage never meet", async () => {
  const backing = new Map<string, StoredValue>();

  const keys: KeyStore = {
    delete: (key) => {
      backing.delete(key);

      return Promise.resolve();
    },
    get: (key) => Promise.resolve(backing.get(key) ?? null),
    list: (prefix) => Promise.resolve([...backing.keys()].filter((key) => key.startsWith(prefix))),
    put: (key, value) => {
      backing.set(key, value);

      return Promise.resolve();
    },
  };

  const pool = new LivePool((name) => new DurableStore(keys, name));
  await pool.apply("a", clientUpdate("a.txt", "alpha"));
  await pool.apply("b", clientUpdate("b.txt", "beta"));

  const aProject = await pool.project("a");
  const bProject = await pool.project("b");
  expect(aProject.file("a.txt")).toBe("alpha");
  expect(aProject.file("b.txt")).toBe(null);
  expect(bProject.file("b.txt")).toBe("beta");
  expect(bProject.file("a.txt")).toBe(null);

  // One shared memory backing partitions the same way.
  const memory = new MemoryStore();
  const memoryPool = new LivePool((name) => memory.fork(name));
  await memoryPool.apply("a", clientUpdate("a.txt", "alpha"));
  await memoryPool.apply("b", clientUpdate("b.txt", "beta"));

  const memoryA = await memoryPool.project("a");
  const memoryB = await memoryPool.project("b");
  expect(memoryA.file("a.txt")).toBe("alpha");
  expect(memoryA.file("b.txt")).toBe(null);
  expect(memoryB.file("b.txt")).toBe("beta");
});

test("the durable store replays the log after a restart", async () => {
  const backing = new Map<string, StoredValue>();

  const keys: KeyStore = {
    delete: (key) => {
      backing.delete(key);

      return Promise.resolve();
    },
    get: (key) => Promise.resolve(backing.get(key) ?? null),
    list: (prefix) => Promise.resolve([...backing.keys()].filter((key) => key.startsWith(prefix))),
    put: (key, value) => {
      backing.set(key, value);

      return Promise.resolve();
    },
  };

  const store = new DurableStore(keys, "p");
  const pool = new LivePool(() => store);

  await pool.apply("p", clientUpdate("a.txt", "v1"));
  await pool.apply("p", clientUpdate("b.txt", "w1"));

  const reloaded = new LivePool(() => new DurableStore(keys, "p"));
  const project = await reloaded.project("p");

  expect(project.file("a.txt")).toBe("v1");
  expect(project.file("b.txt")).toBe("w1");
});

interface RoomRecorder {
  readonly sender: RoomSender;
  readonly sent: ServerMessage[];
  readonly broadcast: { exclude?: string; message: ServerMessage }[];
  readonly closed: { code: number; reason: string }[];
}

const recorder = (): RoomRecorder => {
  const sent: ServerMessage[] = [];
  const broadcast: { exclude?: string; message: ServerMessage }[] = [];
  const closed: { code: number; reason: string }[] = [];

  return {
    broadcast,
    closed,
    sender: {
      broadcast: (message, exclude) => {
        broadcast.push({ exclude, message });
      },
      close: (code, reason) => {
        closed.push({ code, reason });
      },
      send: (message) => {
        sent.push(message);
      },
    },
    sent,
  };
};

test("the room admits the token, applies updates and tracks presence", async () => {
  const pool = poolOn(new MemoryStore());
  const rates = new ConnectionRates();

  const join = recorder();
  await joined(pool, "room", "c0", join.sender);

  expect(join.sent.length).toBe(3);
  expect(join.sent[0]).toEqual({ connection: "c0", type: "welcome" });
  expect(join.sent[1]?.type).toBe("sync.sv");

  const forged = {
    origin: "agent",
    type: "sync.update" as const,
    update: clientUpdate("a.txt", "hi"),
  };

  // A client update persists before it broadcasts, back to the sender too:
  // the echo carries the version that tells the tab its edit is saved.
  const room = recorder();
  await onMessage(
    pool,
    rates,
    "room",
    "c1",
    "Ada",
    // A tab that claims to be the agent: the claim must not reach anyone.
    parseClient(forged),
    room.sender,
  );

  expect(room.closed.length).toBe(0);
  expect(room.broadcast.length).toBe(1);
  expect(room.broadcast[0]?.message).not.toHaveProperty("origin");
  expect(room.broadcast[0]?.exclude).toBeUndefined();
  const roomProject = await pool.project("room");
  expect(roomProject.file("a.txt")).toBe("hi");

  // Presence sets and leaves.
  await onMessage(
    pool,
    rates,
    "room",
    "c1",
    "Ada",
    parseClient({
      selection: { artboard: "a" },
      type: "presence.set",
    }),
    room.sender,
  );

  expect(
    room.broadcast.filter((item) => item.message.type === "presence.list").length,
  ).toBeGreaterThan(0);

  const project = await pool.project("room");
  expect(project.listPresence().length).toBe(1);

  // Authorship is stamped by the room from the session, never claimed:
  // the claim "agent" never reaches the document.
  expect(project.listPresence()[0]?.presence.author).toBe("Ada");
  expect(project.listPresence()[0]?.presence.author).not.toBe("agent");

  // A forged author on the wire is dropped by the schema, not the room.
  // SAFETY: the probe forges a field the schema never declares; the cast only names the hostile input.
  const forgedPresence = parseClient({
    author: "Ryuz",
    selection: { artboard: "a" },
    type: "presence.set",
  } as never);

  expect("author" in forgedPresence).toBe(false);

  // Oversize selection strings never parse.
  expect(() =>
    parseClient({
      selection: { artboard: "x".repeat(200) },
      type: "presence.set",
    }),
  ).toThrow();

  await left(pool, rates, "room", "c1", room.sender);

  expect(project.listPresence().length).toBe(0);
});

test("screenshots come only from the asked tab, once, as real PNGs", async () => {
  const pool = poolOn(new MemoryStore());
  const project = await pool.project("shots");
  const sent: { connection: string; id: string }[] = [];

  project.setPresence("c1", "Ada", { at: Date.now(), selection: null, shots: true });
  project.setPresence("c2", "Bo", { at: Date.now(), selection: null, shots: true });

  const asked = project.requestShot((connection, message) => {
    sent.push({ connection, id: message.id });
  }, 50);

  expect(sent.length).toBe(1);
  const [first] = sent;

  // A real 1x1 transparent PNG: signature, IHDR, one-deflated-pixel IDAT.
  const png1x1 =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR4nGNgAAIAAAUAAXpeqz8AAAAASUVORK5CYII=";

  // A second tab cannot answer for the asked one.
  expect(project.resolveShot(first?.id ?? "", png1x1, "c2")).toBe(false);

  // The asked tab's real PNG resolves, with its identity attached.
  expect(project.resolveShot(first?.id ?? "", png1x1, "c1")).toBe(true);
  const answer = await asked;
  expect(answer.provider).toBe("c1");
  expect(answer.png).toBe(png1x1);

  // The same answer counts once: a replay is ignored.
  expect(project.resolveShot(first?.id ?? "", png1x1, "c1")).toBe(false);

  // Garbage from the provider answers nothing instead of poisoning the agent.
  const askedBad = project.requestShot((connection, message) => {
    project.resolveShot(message.id, "not a png", connection);
  }, 50);

  const badAnswer = await askedBad;
  expect(badAnswer.png).toBe(null);

  // A PNG larger than the bound answers nothing too.
  const wide = Buffer.from(png1x1, "base64");
  wide.writeUInt32BE(5000, 16);

  const askedWide = project.requestShot((connection, message) => {
    project.resolveShot(message.id, wide.toString("base64"), connection);
  }, 50);

  const wideAnswer = await askedWide;
  expect(wideAnswer.png).toBe(null);
});

test("a refused update answers state and spares the document", async () => {
  const pool = poolOn(new MemoryStore());
  const rates = new ConnectionRates();
  const room = recorder();
  await pool.agentCreate("safe", {
    file: "a.txt",
    key: "seed",
    text: "keep",
  });
  const keptProject = await pool.project("safe");
  const before = keptProject.fingerprint();

  await Promise.all(
    ["!!!", "aGVsbG8="].map((update) =>
      onMessage(
        pool,
        rates,
        "safe",
        "evil",
        "Mallory",
        parseClient({ type: "sync.update", update }),
        room.sender,
      ),
    ),
  );

  // An oversize message is too big to parse as JSON events, but the room
  // still answers with state instead of hanging up.
  await onMessage(
    pool,
    rates,
    "safe",
    "evil",
    "Mallory",
    { type: "sync.update", update: `x${"y".repeat(600_000)}` },
    room.sender,
  );

  expect(room.closed.length).toBe(0);
  expect(room.broadcast.length).toBe(0);

  const states = room.sent.filter((event) => event.type === "sync.update");
  const errors = room.sent.filter((event) => event.type === "error");

  expect(states.length).toBe(3);
  expect(errors.length).toBe(3);
  const safeFingerprint = await pool.project("safe");
  expect(safeFingerprint.fingerprint()).toBe(before);

  // The author continues on the same socket: a later valid update applies.
  // It edits the server's own items, so identities line up.
  const continued = await pool.project("safe");
  const continuedCopy = new Y.Doc();
  Y.applyUpdate(continuedCopy, decodeUpdate(continued.checkpoint()));
  const continuedBefore = Y.encodeStateVector(continuedCopy);
  continuedCopy.getMap<Y.Text>("files").get("a.txt")?.insert(4, " plus more");
  await onMessage(
    pool,
    rates,
    "safe",
    "evil",
    "Mallory",
    parseClient({
      type: "sync.update",
      update: encodeUpdate(Y.encodeStateAsUpdate(continuedCopy, continuedBefore)),
    }),
    room.sender,
  );

  const safeProject = await pool.project("safe");
  expect(safeProject.file("a.txt")).toBe("keep plus more");
});

test("two valid edits can merge into broken code without refusal", async () => {
  const pool = poolOn(new MemoryStore());
  await pool.apply("merge", clientUpdate("a.tsx", "export default function A() { return 1; }\n"));

  // One side opens parens in the same text it already holds: the update
  // carries the server's own item identities, the merge does not parse,
  // and the room orders it anyway instead of locking the author out.
  const project = await pool.project("merge");
  const copy = new Y.Doc();
  Y.applyUpdate(copy, decodeUpdate(project.checkpoint()));
  const before = Y.encodeStateVector(copy);
  copy.getMap<Y.Text>("files").get("a.tsx")?.insert(0, "(((");

  await pool.apply("merge", encodeUpdate(Y.encodeStateAsUpdate(copy, before)));

  const mergeProject = await pool.project("merge");
  const text = mergeProject.file("a.tsx") ?? "";
  expect(text.startsWith("(((")).toBe(true);
});

test("an agent can repair a file it broke", async () => {
  const pool = poolOn(new MemoryStore());
  await pool.agentCreate("fix", {
    file: "a.tsx",
    key: "seed",
    text: "export default 1\n",
  });

  // Breaking a parsing file through MCP refuses.
  let refused = false;

  try {
    await pool.agentText("fix", {
      file: "a.tsx",
      key: "break",
      next: "export default ((",
      old: "export default 1",
    });
  } catch {
    refused = true;
  }

  expect(refused).toBe(true);

  // Breaking it through a browser update lands anyway; the agent can then
  // repair step by step through intermediate states that do not parse.
  const fixProject = await pool.project("fix");
  const fixCopy = new Y.Doc();
  Y.applyUpdate(fixCopy, decodeUpdate(fixProject.checkpoint()));
  const fixBefore = Y.encodeStateVector(fixCopy);
  const fixText = fixCopy.getMap<Y.Text>("files").get("a.tsx");

  if (fixText === undefined || fixText === null) {
    throw new Error("no file to break");
  }

  fixText.delete(15, 2);
  fixText.insert(15, "((");

  await pool.apply("fix", encodeUpdate(Y.encodeStateAsUpdate(fixCopy, fixBefore)));

  const repair = await pool.agentText("fix", {
    file: "a.tsx",
    key: "repair",
    next: "export default (1)\n",
    old: "export default ((",
  });

  expect(repair.text).toContain("applied as update");
  const fixProjectFinal = await pool.project("fix");
  expect(fixProjectFinal.file("a.tsx")).toBe("export default (1)\n");
});

test("the protocol rejects garbage with a reason", () => {
  // SAFETY: the casts feed unvalidated wire input: the parsers must throw.
  const badClient = { type: "nope" } as never;
  // SAFETY: the casts feed unvalidated wire input: the parsers must throw.
  const badServer = { type: "nope" } as never;
  expect(() => parseClient(badClient)).toThrow("invalid live message");
  expect(parseServer({ reason: "x", type: "error" }).type).toBe("error");
  expect(() => parseServer(badServer)).toThrow("invalid live event from the server");
  expect(() => decodeUpdate("!!!")).toThrow();
});

/**
 * The pool throws domain refusals; the room actions return them. Shape
 * pool results like the actions do, so the operations run the same path
 * as over the route.
 */
const asAction = <T>(result: Promise<T>): Promise<T | AgentRefusal> =>
  result.then(
    (value) => value,
    (error) => {
      if (error instanceof LiveError) {
        const refused = refusalOf(error);

        if (refused !== null) {
          return refused;
        }
      }

      throw error;
    },
  );

const agentNet = (pool: LivePool): AgentNet => ({
  createFile: (name, call) =>
    asAction(pool.agentCreate(name, call)).then((out) =>
      "refused" in out ? out : stripUpdate(out),
    ),
  editCanvas: (name, call) =>
    asAction(pool.agentCanvas(name, call)).then((out) =>
      "refused" in out
        ? out
        : {
            artboards: out.project.manifest().artboards.length,
            text: out.text,
            version: out.version,
          },
    ),
  editText: (name, call) =>
    asAction(pool.agentText(name, call)).then((out) => ("refused" in out ? out : stripUpdate(out))),
  owns: () => Promise.resolve(true),
  shot: () => Promise.resolve({ missing: [], png: null, provider: "" }),
  state: async (name) => {
    const project = await pool.project(name);
    const { canvas, files, version } = project.snapshot();

    return {
      canvas,
      files,
      presence: [],
      version,
    };
  },
  listProjects: () => Promise.resolve([{ id: "agent", name: "Agent", updatedAt: 0 }]),
  createProject: (name) => Promise.resolve({ id: "agent", name, updatedAt: 0 }),
});

const stripUpdate = <T extends { update: string | null }>(result: T): Omit<T, "update"> => {
  const { update: _update, ...rest } = result;

  return rest;
};

const callAgent = (
  net: AgentNet,
  name: string,
  args: JsonValue,
  key = "key-1",
): Promise<AgentAnswer> => handleAgent(net, name, args, key);

const valueOf = (answer: AgentAnswer): JsonValue => {
  if (!("value" in answer)) {
    throw new Error(`expected a value, got error: ${answer.error}`);
  }

  return answer.value;
};

const errorOf = (answer: AgentAnswer): string => {
  if (!("error" in answer)) {
    throw new Error(`expected an error, got value: ${JSON.stringify(answer.value)}`);
  }

  return answer.error;
};

test("the agent endpoint edits exactly, refuses safely, and retries idempotently", async () => {
  const pool = poolOn(new MemoryStore());
  const net = agentNet(pool);

  const created = await callAgent(net, "write", [
    "mcp",
    "a.tsx",
    "export default function A() { return <main><h1>Hi</h1></main>; }",
  ]);

  expect(valueOf(created)).toEqual({ file: "a.tsx" });

  const added = await callAgent(net, "update", [
    "mcp",
    [{ file: "a.tsx", height: 400, id: "a", name: "A", op: "add", width: 600 }],
  ]);

  expect(valueOf(added)).toEqual({ artboards: 1 });

  const seenAnswer = await callAgent(net, "canvas", ["mcp"]);

  // SAFETY: the canvas call answers artboards with ids and the open list.
  const seen = valueOf(seenAnswer) as {
    artboards: { id: string }[];
    open: unknown[];
  };

  expect(seen.artboards.map((artboard) => artboard.id)).toEqual(["a"]);
  expect(seen.open).toEqual([]);

  // Display names hold any printable characters: the room shares the
  // client's validator, so colons pass here and are sanitized only where
  // a name becomes a file name.
  const renamed = await callAgent(net, "update", [
    "mcp",
    [{ id: "a", name: "Poster: launch/day one", op: "rename" }],
  ]);

  expect(valueOf(renamed)).toEqual({ artboards: 1 });

  const renamedAnswer = await callAgent(net, "canvas", ["mcp"]);

  // SAFETY: the canvas call answers artboards with names.
  const renamedCanvas = valueOf(renamedAnswer) as {
    artboards: { name: string }[];
  };

  expect(renamedCanvas.artboards.map((artboard) => artboard.name)).toEqual([
    "Poster: launch/day one",
  ]);

  const source = valueOf(await callAgent(net, "read", ["mcp", "a.tsx"]));

  expect(String(source)).toContain("<h1>Hi</h1>");

  // A mismatch refuses with the closest current text.
  const miss = await callAgent(net, "edit", ["mcp", "a.tsx", "no such headline anywhere", "Bye"]);

  expect(errorOf(miss)).toContain("closest");

  // An edit that stops parsing refuses and the project stays as it was.
  const broken = await callAgent(net, "edit", [
    "mcp",
    "a.tsx",
    "export default function A() { return <main><h1>Hi</h1></main>; }",
    "export default ((",
  ]);

  expect(errorOf(broken)).toContain("a.tsx");
  const agentProject = await pool.project("mcp");
  expect(agentProject.file("a.tsx")).toContain("<h1>Hi</h1>");

  // The same key answers the first result instead of applying twice.
  const attempt = "retry-1";

  const first = await callAgent(
    net,
    "edit",
    ["mcp", "a.tsx", "<h1>Hi</h1>", "<h1>Hey</h1>"],
    attempt,
  );

  const second = await callAgent(
    net,
    "edit",
    ["mcp", "a.tsx", "<h1>Hi</h1>", "<h1>Hey</h1>"],
    attempt,
  );

  expect(valueOf(second)).toEqual(valueOf(first));
  expect(agentProject.file("a.tsx")).not.toContain("<h1>Hey</h1><h1>Hey</h1>");

  // The same key with different arguments is a different call: both
  // apply instead of the second wearing the first call's answer.
  const other = await callAgent(
    net,
    "edit",
    ["mcp", "a.tsx", "<h1>Hey</h1>", "<h1>Hey again</h1>"],
    attempt,
  );

  expect("value" in other).toBe(true);
  expect(agentProject.file("a.tsx")).toContain("<h1>Hey again</h1>");

  // Canvas ops are atomic: the bad op refuses the whole batch.
  const badBatch = await callAgent(net, "update", [
    "mcp",
    [
      { id: "a", op: "move", x: 5, y: 5 },
      { id: "ghost", op: "move", x: 1, y: 1 },
    ],
  ]);

  expect("error" in badBatch).toBe(true);

  const moved = await callAgent(net, "update", ["mcp", [{ id: "a", op: "move", x: 50, y: 60 }]]);

  expect(valueOf(moved)).toEqual({ artboards: 1 });

  // No tab open: the screenshot says so instead of failing.
  const shot = await callAgent(net, "screenshot", ["mcp"]);

  expect(errorOf(shot)).toContain("No editor tab");

  // Another account's project and a missing one answer unknown at the
  // route, where ownership is proved; this layer only names the project.
  // A call without its project answers 200 with the signature; only an
  // unknown name throws, which the route answers 400. Unknown names throw
  // synchronously, so the refusal below rides a promise either way.
  const refused = (name: string, args: JsonValue): Promise<AgentAnswer> =>
    Promise.resolve().then(() => callAgent(net, name, args));

  expect(errorOf(await refused("canvas", []))).toContain("studio.canvas takes (project)");
  await expect(refused("teleport", ["mcp"])).rejects.toThrow("malformed");
});

test("the agent endpoint caps its string arguments at decode", async () => {
  const pool = poolOn(new MemoryStore());
  const net = agentNet(pool);

  // A replacement past the file bound refuses at the schema, before the
  // room ever sees it, with the signature and the reason.
  expect(errorOf(await callAgent(net, "write", ["mcp", "big.tsx", "x".repeat(300_000)]))).toContain(
    "studio.write takes (project, file, text)",
  );

  expect(errorOf(await callAgent(net, "read", ["mcp", `a${"a".repeat(300)}.tsx`]))).toContain(
    "studio.read takes (project, file)",
  );
});

test("the screenshot answers PNG and missing artboards, the canvas its open tabs", async () => {
  const pool = poolOn(new MemoryStore());
  const seen = await pool.project("shot-attr");
  seen.setPresence("c1", "Ada", {
    at: Date.now(),
    selection: { artboard: "a", element: undefined },
    shots: true,
  });

  const png1x1 =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR4nGNgAAIAAAUAAXpeqz8AAAAASUVORK5CYII=";

  const named: AgentNet = {
    createFile: (name, call) =>
      asAction(pool.agentCreate(name, call)).then((out) =>
        "refused" in out ? out : stripUpdate(out),
      ),
    editCanvas: (name, call) =>
      asAction(pool.agentCanvas(name, call)).then((out) =>
        "refused" in out
          ? out
          : {
              artboards: out.project.manifest().artboards.length,
              text: out.text,
              version: out.version,
            },
      ),
    editText: (name, call) =>
      asAction(pool.agentText(name, call)).then((out) =>
        "refused" in out ? out : stripUpdate(out),
      ),
    owns: () => Promise.resolve(true),
    shot: () => Promise.resolve({ missing: ["ghost"], png: png1x1, provider: "c1" }),
    state: () => {
      const { canvas, files, version } = seen.snapshot();

      return Promise.resolve({
        canvas,
        files,
        presence: seen.listPresence().map(({ connection, presence }) => ({ connection, presence })),
        version,
      });
    },
    listProjects: () => Promise.resolve([]),
    createProject: (name) => Promise.resolve({ id: "shot-attr", name, updatedAt: 0 }),
  };

  const shotAnswer = await callAgent(named, "screenshot", ["shot-attr"]);

  // SAFETY: the screenshot call answers the PNG with its missing list.
  const shot = valueOf(shotAnswer) as {
    missing: string[];
    png: string;
  };

  expect(shot.png).toBe(png1x1);
  expect(shot.missing).toEqual(["ghost"]);

  const openAnswer = await callAgent(named, "canvas", ["shot-attr"]);

  // SAFETY: the canvas call answers the open tabs with author and artboard.
  const open = valueOf(openAnswer) as {
    open: { artboard: string; author: string }[];
  };

  expect(open.open).toEqual([{ artboard: "a", author: "Ada" }]);
});

test("snapshots keep the document and survive an interrupted rewrite", async () => {
  const backing = new Map<string, StoredValue>();

  const keys: KeyStore = {
    delete: (key) => {
      backing.delete(key);

      return Promise.resolve();
    },
    get: (key) => Promise.resolve(backing.get(key) ?? null),
    list: (prefix) => Promise.resolve([...backing.keys()].filter((key) => key.startsWith(prefix))),
    put: (key, value) => {
      backing.set(key, value);

      return Promise.resolve();
    },
  };

  const pool = new LivePool(() => new DurableStore(keys, "p"));
  await pool.apply("p", clientUpdate("a.txt", "v1"));
  await pool.apply("p", clientUpdate("b.txt", "w1"));
  const snapshotProject = await pool.project("p");
  const before = snapshotProject.fingerprint();

  // Snapshot, then crash before the log cleanup: the replay doubles up,
  // harmlessly.
  const project = await pool.project("p");
  await new DurableStore(keys, "p").snapshot(
    project.checkpoint(),
    project.version,
    project.exportAnswers(),
  );

  const reloaded = new LivePool(() => new DurableStore(keys, "p"));

  const reloadedFingerprintProject = await reloaded.project("p");
  expect(reloadedFingerprintProject.fingerprint()).toBe(before);
});

test("snapshots larger than one storage value round-trip in parts", async () => {
  const backing = new Map<string, StoredValue>();

  const keys: KeyStore = {
    delete: (key) => {
      backing.delete(key);

      return Promise.resolve();
    },
    get: (key) => Promise.resolve(backing.get(key) ?? null),
    list: (prefix) => Promise.resolve([...backing.keys()].filter((key) => key.startsWith(prefix))),
    put: (key, value) => {
      backing.set(key, value);

      return Promise.resolve();
    },
  };

  // Forty 100 KB files: 4 MB total, chunked well above the 1 MB part cap,
  // every file under its own bound.
  const pool = new LivePool(() => new DurableStore(keys, "p"));

  await Promise.all(
    Array.from({ length: 40 }, (_, i) =>
      pool.agentCreate("p", {
        file: `bulk-${i}.txt`,
        key: `bulk-${i}`,
        text: "x".repeat(100_000),
      }),
    ),
  );

  const reloaded = new LivePool(() => new DurableStore(keys, "p"));

  const bulkProject = await reloaded.project("p");
  expect(bulkProject.file("bulk-39.txt")?.length).toBe(100_000);
  const bulkReloaded = await reloaded.project("p");
  const bulkPool = await pool.project("p");
  expect(bulkReloaded.fingerprint()).toBe(bulkPool.fingerprint());
});

const settleOffline = async (sim: Sim, client: StudioClient, remaining: number): Promise<void> => {
  if (remaining === 0) {
    return;
  }

  await sim.pump(2);
  const serverText = await sim.serverText("doc.txt");

  const synced = client.pendingCount === 0 && serverText.includes("typed offline");

  if (!synced) {
    await settleOffline(sim, client, remaining - 1);
  }
};

test("a delete made while offline reaches the server on reconnect", async () => {
  const sim = new Sim(() => 0, {
    delayIn: 0,
    delayOut: 0,
    dropIn: 0,
    dropOut: 0,
    dupIn: 0,
    dupOut: 0,
  });

  const restore = installFakes(sim);

  try {
    await sim.pool.agentCreate("chaos", {
      file: "doc.txt",
      key: "offline-delete-seed",
      text: "keep this\nremove me\n",
    });

    // No beats during the test: the reconnect alone must carry the delete.
    const client = new StudioClient(
      "ws://sim",
      "c0",
      {},
      { heartbeatMs: 60_000, retryDelay: () => 0 },
    );

    client.connect();
    await sim.pump(6);

    // The socket dies, then the person deletes a whole line offline.
    sim.drop("c0");
    const view = client.view.get("doc.txt") ?? "";
    const at = view.indexOf("remove me\n");

    expect(at).toBeGreaterThanOrEqual(0);
    await client.submitEdits([
      {
        end: at + "remove me\n".length,
        file: "doc.txt",
        insert: "",
        start: at,
      },
    ]);
    expect(client.pendingCount).toBe(1);
    expect(await sim.serverText("doc.txt")).toContain("remove me");

    // The reconnect resends the full diff, delete set included, even
    // though the state vectors never moved: no further typing needed.
    await sim.pump(10);
    expect(client.pendingCount).toBe(0);
    expect(await sim.serverText("doc.txt")).not.toContain("remove me");
    expect(await sim.serverText("doc.txt")).toContain("keep this");

    client.close();
  } finally {
    restore();
  }
}, 30_000);

test("a delete lost on a dying socket reaches the server after reconnect", async () => {
  const sim = new Sim(() => 0, {
    delayIn: 0,
    delayOut: 0,
    dropIn: 0,
    dropOut: 0,
    dupIn: 0,
    dupOut: 0,
  });

  const restore = installFakes(sim);

  try {
    await sim.pool.agentCreate("chaos", {
      file: "doc.txt",
      key: "lost-delete-seed",
      text: "keep this\nremove me\n",
    });

    // No beats during the test: the reconnect alone must carry the delete.
    const client = new StudioClient(
      "ws://sim",
      "c0",
      {},
      { heartbeatMs: 60_000, retryDelay: () => 0 },
    );

    client.connect();
    await sim.pump(6);

    const view = client.view.get("doc.txt") ?? "";
    const at = view.indexOf("remove me\n");

    expect(at).toBeGreaterThanOrEqual(0);
    await client.submitEdits([
      {
        end: at + "remove me\n".length,
        file: "doc.txt",
        insert: "",
        start: at,
      },
    ]);

    // The update dies with the socket: pull it from the outbox, then drop.
    const lost = sim.outbox.findIndex(
      (item) => item.conn === "c0" && parseClient(JSON.parse(item.data)).type === "sync.update",
    );

    expect(lost).toBeGreaterThanOrEqual(0);
    sim.outbox.splice(lost, 1);
    sim.drop("c0");
    expect(await sim.serverText("doc.txt")).toContain("remove me");

    // The reconnect resends what the dead socket swallowed: no further typing.
    await sim.pump(10);
    expect(await sim.serverText("doc.txt")).not.toContain("remove me");
    expect(await sim.serverText("doc.txt")).toContain("keep this");

    client.close();
  } finally {
    restore();
  }
}, 30_000);

test("a delete refused by the update budget reaches the server without retyping", async () => {
  const sim = new Sim(() => 0, {
    delayIn: 0,
    delayOut: 0,
    dropIn: 0,
    dropOut: 0,
    dupIn: 0,
    dupOut: 0,
  });

  const restore = installFakes(sim);

  try {
    await sim.pool.agentCreate("chaos", {
      file: "doc.txt",
      key: "budget-delete-seed",
      text: "keep this\nremove me\n",
    });

    const client = new StudioClient("ws://sim", "c0", {}, { heartbeatMs: 0, retryDelay: () => 0 });

    client.connect();
    await sim.pump(6);

    // The first delivery refuses like an exhausted update budget; the
    // budget refills, so the resend adopts. The harness has no gates, so
    // the pool refuses directly at the room's boundary.
    const realApply = sim.pool.apply.bind(sim.pool);
    let refused = false;

    sim.pool.apply = (name: string, update: string, origin: TransactionOrigin = null) => {
      if (!refused) {
        refused = true;

        return Promise.reject(
          new LiveError("LIVE_CHANGE", "slow down: the project is over its update budget"),
        );
      }

      return realApply(name, update, origin);
    };

    const view = client.view.get("doc.txt") ?? "";
    const at = view.indexOf("remove me\n");

    expect(at).toBeGreaterThanOrEqual(0);
    await client.submitEdits([
      {
        end: at + "remove me\n".length,
        file: "doc.txt",
        insert: "",
        start: at,
      },
    ]);

    // One-way degradation from here: every server reply is lost, so only
    // the heartbeat's own resend can carry the delete, never a vector
    // round trip. Pump by hand to drop the inbox between delivery and
    // receipt; rounds recurse like settleOffline because each delivery
    // enables the next.
    const degrade = async (rounds: number): Promise<void> => {
      if (rounds === 0) {
        return;
      }

      sim.now += 100;
      await sim.flushOut();
      sim.inbox.length = 0;
      sim.flushIn();

      for (const fn of sim.timers.splice(0)) {
        fn();
      }

      await degrade(rounds - 1);
    };

    await degrade(6);

    expect(refused).toBe(true);
    expect(await sim.serverText("doc.txt")).not.toContain("remove me");
    expect(await sim.serverText("doc.txt")).toContain("keep this");

    client.close();
  } finally {
    restore();
  }
}, 30_000);

test("concurrent first loads share one storage read", async () => {
  let loads = 0;
  const backing = new MemoryStore();

  const pool = new LivePool((name) => {
    const slice = backing.fork(name);

    return {
      append: (update, answer) => slice.append(update, answer),
      load: (): Promise<StoredDocument> => {
        loads += 1;

        return slice.load();
      },
      shouldSnapshot: () => slice.shouldSnapshot(),
      snapshot: (state, clock, answers) => slice.snapshot(state, clock, answers),
    };
  });

  await Promise.all([pool.project("shared"), pool.project("shared"), pool.project("shared")]);

  expect(loads).toBe(1);
});

test("an offline client syncs what the socket swallowed", async () => {
  const sim = new Sim(() => 0, {
    delayIn: 0,
    delayOut: 0,
    dropIn: 0,
    dropOut: 0,
    dupIn: 0,
    dupOut: 0,
  });

  const restore = installFakes(sim);

  try {
    await sim.pool.agentCreate("chaos", {
      file: "doc.txt",
      key: "offline-seed",
      text: "start\n",
    });

    const client = new StudioClient("ws://sim", "c0", {}, { heartbeatMs: 0, retryDelay: () => 0 });

    client.connect();
    await sim.pump(6);

    // Kill the socket, type offline, watch the reconnect resend it.
    sim.drop("c0");
    await client.submitEdits([{ end: 6, file: "doc.txt", insert: "typed offline\n", start: 6 }]);
    expect(client.pendingCount).toBe(1);
    await settleOffline(sim, client, 50);

    expect(client.pendingCount).toBe(0);
    const finalText = await sim.serverText("doc.txt");

    expect(finalText).toContain("typed offline");

    client.close();
  } finally {
    restore();
  }
}, 30_000);

test("100 parallel screenshots share one provider round trip", async () => {
  const pool = poolOn(new MemoryStore());
  const project = await pool.project("burst");
  const sent: { connection: string; id: string }[] = [];

  project.setPresence("c1", "Ada", { at: Date.now(), selection: null, shots: true });

  // A real 1x1 transparent PNG, as in the shot test above.
  const png1x1 =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR4nGNgAAIAAAUAAXpeqz8AAAAASUVORK5CYII=";

  const calls = Array.from({ length: 100 }, () =>
    project.requestShot((connection, message) => {
      sent.push({ connection, id: message.id });
      // Answer a tick later, so all 100 callers attach to the flight first.
      queueMicrotask(() => {
        project.resolveShot(message.id, png1x1, connection);
      });
    }, 15_000),
  );

  const answers = await Promise.all(calls);

  // One provider round trip, not one PNG encode per caller.
  expect(sent.length).toBeLessThanOrEqual(3);

  for (const answer of answers) {
    expect(answer.png).toBe(png1x1);
    expect(answer.provider).toBe("c1");
  }
});

test("200 quick text edits never show the author older text and converge on a second client", async () => {
  const sim = new Sim(() => 0, {
    delayIn: 0,
    delayOut: 0,
    dropIn: 0,
    dropOut: 0,
    dupIn: 0,
    dupOut: 0,
  });

  const restore = installFakes(sim);

  try {
    await sim.pool.agentCreate("chaos", {
      file: "doc.txt",
      key: "converge-seed",
      text: "start\n",
    });

    const author = new StudioClient("ws://sim", "c0", {}, { heartbeatMs: 0, retryDelay: () => 0 });

    const other = new StudioClient("ws://sim", "c1", {}, { heartbeatMs: 0, retryDelay: () => 0 });

    author.connect();
    other.connect();

    // Both tabs join before the first keystroke: the seed is the base the
    // 200 appends measure against. Recursion, not await-in-loop: each
    // pump must settle before the next one runs.
    const settleJoin = async (remaining: number): Promise<void> => {
      if (
        remaining === 0 ||
        (author.view.get("doc.txt") === "start\n" && other.view.get("doc.txt") === "start\n")
      ) {
        return;
      }

      await sim.pump(2);
      await settleJoin(remaining - 1);
    };

    await settleJoin(20);

    expect(author.view.get("doc.txt")).toBe("start\n");
    expect(other.view.get("doc.txt")).toBe("start\n");

    // The edits apply locally at once, so no await inside the loop: all
    // 200 land back to back, like fast typing with no room round trip.
    const sent: Promise<{ version: number }>[] = [];

    for (let i = 0; i < 200; i += 1) {
      const before = author.view.get("doc.txt") ?? "";

      sent.push(
        author.submitEdits([
          { end: before.length, file: "doc.txt", insert: `line ${i}\n`, start: before.length },
        ]),
      );

      const after = author.view.get("doc.txt") ?? "";

      // The author's own view moves forward on every keystroke: it never
      // shows an older text again, even before the room answers.
      expect(after.endsWith(`line ${i}\n`)).toBe(true);
      expect(after.length).toBeGreaterThan(before.length);
    }

    await Promise.all(sent);

    // Both clients and the server end identical, with every line in order.
    const settleConverged = async (remaining: number): Promise<void> => {
      if (
        remaining === 0 ||
        (other.view.get("doc.txt") === author.view.get("doc.txt") && author.pendingCount === 0)
      ) {
        return;
      }

      await sim.pump(4);
      await settleConverged(remaining - 1);
    };

    await settleConverged(50);

    expect(author.pendingCount).toBe(0);
    expect(other.view.get("doc.txt")).toBe(author.view.get("doc.txt"));

    const text = author.view.get("doc.txt") ?? "";
    const lines = text.split("\n");

    expect(lines[0]).toBe("start");

    for (let i = 0; i < 200; i += 1) {
      expect(lines[i + 1]).toBe(`line ${i}`);
    }

    expect(await sim.serverText("doc.txt")).toBe(text);

    author.close();
    other.close();
  } finally {
    restore();
  }
}, 30_000);

test("two tabs adding an artboard of the same kind at once keep both", async () => {
  const sim = new Sim(() => 0, {
    delayIn: 0,
    delayOut: 0,
    dropIn: 0,
    dropOut: 0,
    dupIn: 0,
    dupOut: 0,
  });

  const restore = installFakes(sim);

  try {
    await sim.pool.agentCreate("chaos", {
      file: "pages/start.tsx",
      key: "board-seed",
      text: newArtboardSource("page", "Start"),
    });
    await sim.pool.agentCanvas("chaos", {
      key: "board-canvas",
      ops: [
        {
          file: "pages/start.tsx",
          height: 1024,
          id: "start",
          name: "Start",
          op: "add",
          path: "/start",
          width: 1440,
          x: 0,
          y: 0,
        },
      ],
    });

    const tabA = new StudioClient("ws://sim", "c0", {}, { heartbeatMs: 0, retryDelay: () => 0 });
    const tabB = new StudioClient("ws://sim", "c1", {}, { heartbeatMs: 0, retryDelay: () => 0 });
    tabA.connect();
    tabB.connect();

    const pumpUntil = async (remaining: number, done: () => boolean): Promise<void> => {
      if (remaining === 0 || done()) {
        return;
      }

      await sim.pump(4);
      await pumpUntil(remaining - 1, done);
    };

    await pumpUntil(
      20,
      () =>
        readManifest(tabA.doc).artboards.length === 1 &&
        readManifest(tabB.doc).artboards.length === 1,
    );

    const imgBoard = {
      file: "images/image.tsx",
      height: 1080,
      id: "image",
      name: "Image",
      width: 1080,
      x: 1520,
      y: 0,
    };

    expect(
      tabA.addArtboard({ artboard: imgBoard, source: newArtboardSource("image", "Image A") }),
    ).toBeNull();
    expect(
      tabB.addArtboard({ artboard: imgBoard, source: newArtboardSource("image", "Image B") }),
    ).toBeNull();

    await pumpUntil(
      30,
      () =>
        readManifest(tabA.doc).artboards.length === 3 &&
        readManifest(tabB.doc).artboards.length === 3 &&
        tabA.pendingCount === 0 &&
        tabB.pendingCount === 0,
    );

    const boardsA = readManifest(tabA.doc).artboards;
    const boardsB = readManifest(tabB.doc).artboards;
    const serverProject = await sim.pool.project("chaos");
    const serverBoards = serverProject.manifest().artboards;

    expect(serverBoards).toHaveLength(3);
    expect(boardsA).toEqual(serverBoards);
    expect(boardsB).toEqual(serverBoards);
    expect(new Set(serverBoards.map((b) => b.id)).size).toBe(3);
    expect(new Set(serverBoards.map((b) => b.file)).size).toBe(3);

    const texts = serverBoards.map((b) => tabA.view.get(b.file) ?? "");
    expect(texts.some((t) => t.includes("Image A"))).toBe(true);
    expect(texts.some((t) => t.includes("Image B"))).toBe(true);

    tabA.close();
    tabB.close();
  } finally {
    restore();
  }
}, 30_000);

test("concurrent edits to the same value converge to the later writer's whole value while disjoint text edits merge", async () => {
  const base = `import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  box: { margin: 0 },
  title: { opacity: 0.5 },
});

export default () => (
  <div {...stylex.attrs(styles.box)}>
    <h1 {...stylex.attrs(styles.title)}>Spring sale starts Monday</h1>
    <p>Hello world</p>
  </div>
);
`;

  const sim = new Sim(() => 0, {
    delayIn: 0,
    delayOut: 0,
    dropIn: 0,
    dropOut: 0,
    dupIn: 0,
    dupOut: 0,
  });

  const restore = installFakes(sim);

  try {
    await sim.pool.agentCreate("chaos", {
      file: "pages/a.tsx",
      key: "repair-seed",
      text: base,
    });

    const tabA = new StudioClient("ws://sim", "c0", {}, { heartbeatMs: 0, retryDelay: () => 0 });
    const tabB = new StudioClient("ws://sim", "c1", {}, { heartbeatMs: 0, retryDelay: () => 0 });
    tabA.connect();
    tabB.connect();

    const settle = async (remaining = 30): Promise<void> => {
      if (remaining === 0) {
        return;
      }

      await sim.pump(4);

      if (
        tabA.view.get("pages/a.tsx") === tabB.view.get("pages/a.tsx") &&
        tabA.view.get("pages/a.tsx") === (await sim.serverText("pages/a.tsx")) &&
        tabA.pendingCount === 0 &&
        tabB.pendingCount === 0
      ) {
        return;
      }

      await settle(remaining - 1);
    };

    await settle();

    // 1. Concurrent opacity edits: 0.5 -> 0.7 (A) and 0.5 -> 0.9 (B, arrives second).
    const before1 = tabA.view.get("pages/a.tsx") ?? "";
    const editA1 = setStyles(before1, before1.indexOf("<h1"), { opacity: 0.7 }).source;
    const editB1 = setStyles(before1, before1.indexOf("<h1"), { opacity: 0.9 }).source;
    void tabA.submitEdits(diffToEdits("pages/a.tsx", before1, editA1));
    void tabB.submitEdits(diffToEdits("pages/a.tsx", before1, editB1));
    await settle();

    const after1 = tabA.view.get("pages/a.tsx") ?? "";
    expect(tabB.view.get("pages/a.tsx")).toBe(after1);
    expect(after1).toContain("opacity: 0.9");
    expect(after1).not.toContain("0.79");
    expect(after1).not.toContain("0.97");
    expect(() => compileEntries(new Map([["pages/a.tsx", after1]]), ["pages/a.tsx"])).not.toThrow();

    // 2. Concurrent opacity with different prefix: 0.9 -> 1 (A) and 0.9 -> 0.4 (B, arrives second).
    const before2 = tabA.view.get("pages/a.tsx") ?? "";
    const editA2 = setStyles(before2, before2.indexOf("<h1"), { opacity: 1 }).source;
    const editB2 = setStyles(before2, before2.indexOf("<h1"), { opacity: 0.4 }).source;
    void tabA.submitEdits(diffToEdits("pages/a.tsx", before2, editA2));
    void tabB.submitEdits(diffToEdits("pages/a.tsx", before2, editB2));
    await settle();

    const after2 = tabA.view.get("pages/a.tsx") ?? "";
    expect(tabB.view.get("pages/a.tsx")).toBe(after2);
    expect(after2).toContain("opacity: 0.4");
    expect(() => compileEntries(new Map([["pages/a.tsx", after2]]), ["pages/a.tsx"])).not.toThrow();

    // 3. Concurrent text edits to the same heading: A -> "Winter sale ends Friday", B -> "Autumn sale starts today".
    const before3 = tabA.view.get("pages/a.tsx") ?? "";
    const tA = findText(tabA.view, "pages/a.tsx", before3.indexOf("<h1"));
    const tB = findText(tabB.view, "pages/a.tsx", before3.indexOf("<h1"));

    if (!tA || !tB) {
      throw new Error("missing heading text");
    }

    void tabA.submitEdits(
      diffToEdits(
        "pages/a.tsx",
        before3,
        writeText(tabA.view, tA, "Winter sale ends Friday").source,
      ),
    );
    void tabB.submitEdits(
      diffToEdits(
        "pages/a.tsx",
        before3,
        writeText(tabB.view, tB, "Autumn sale starts today").source,
      ),
    );
    await settle();

    const after3 = tabA.view.get("pages/a.tsx") ?? "";
    expect(tabB.view.get("pages/a.tsx")).toBe(after3);
    expect(after3).toContain(">Autumn sale starts today<");
    expect(() => compileEntries(new Map([["pages/a.tsx", after3]]), ["pages/a.tsx"])).not.toThrow();

    // 4. Person and agent change the same value concurrently: agent lands 0.8 first, person's 0.2 arrives second.
    const before4 = tabA.view.get("pages/a.tsx") ?? "";
    const personEdit = setStyles(before4, before4.indexOf("<h1"), { opacity: 0.2 }).source;
    await sim.pool.agentText("chaos", {
      file: "pages/a.tsx",
      key: "agent-race",
      next: "opacity: 0.8",
      old: "opacity: 0.4",
    });
    void tabA.submitEdits(diffToEdits("pages/a.tsx", before4, personEdit));
    await settle();

    const after4 = tabA.view.get("pages/a.tsx") ?? "";
    expect(tabB.view.get("pages/a.tsx")).toBe(after4);
    expect(after4).toContain("opacity: 0.2");
    expect(() => compileEntries(new Map([["pages/a.tsx", after4]]), ["pages/a.tsx"])).not.toThrow();

    // 5. Concurrent addition of the SAME new property on styles.box: A adds padding: 12, B adds padding: 24.
    const before5 = tabA.view.get("pages/a.tsx") ?? "";
    const editA5 = setStyles(before5, before5.indexOf("<div"), { padding: 12 }).source;
    const editB5 = setStyles(before5, before5.indexOf("<div"), { padding: 24 }).source;
    void tabA.submitEdits(diffToEdits("pages/a.tsx", before5, editA5));
    void tabB.submitEdits(diffToEdits("pages/a.tsx", before5, editB5));
    await settle();

    const after5 = tabA.view.get("pages/a.tsx") ?? "";
    expect(tabB.view.get("pages/a.tsx")).toBe(after5);
    expect(after5.match(/\bpadding:/gu)?.length).toBe(1);
    expect(after5).toContain("padding: 24");
    expect(() => compileEntries(new Map([["pages/a.tsx", after5]]), ["pages/a.tsx"])).not.toThrow();

    // 6. Both type into one <p>: insertions at different places keep both.
    const before6 = tabA.view.get("pages/a.tsx") ?? "";
    const pAt = before6.indexOf("Hello world");
    void tabA.submitEdits([{ end: pAt, file: "pages/a.tsx", insert: "Oh, ", start: pAt }]);
    void tabB.submitEdits([{ end: pAt + 11, file: "pages/a.tsx", insert: "!", start: pAt + 11 }]);
    await settle();

    const after6 = tabA.view.get("pages/a.tsx") ?? "";
    expect(tabB.view.get("pages/a.tsx")).toBe(after6);
    expect(after6).toContain("<p>Oh, Hello world!</p>");

    tabA.close();
    tabB.close();
  } finally {
    restore();
  }
}, 30_000);
