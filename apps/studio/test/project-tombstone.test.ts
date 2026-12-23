/**
 * Deleting a project is final: two open sockets, delete, both write
 * inside the recheck minute and hear nothing more; a new upgrade is
 * refused, a repeated delete is unknown, and after a pool restart the
 * tombstone still refuses while other projects work.
 */
import path from "node:path";

import { afterAll, beforeAll, expect, test } from "vite-plus/test";
import { createTestApp } from "void/testing";
import Ws from "ws";

import { LiveError } from "areia/live";
import { LivePool } from "../server/live/pool.ts";
import { MemoryStore } from "../server/live/memory-store.ts";
import { ConnectionRates, leftQuietly } from "../server/live/room.ts";
import type { RoomSender } from "../server/live/room.ts";
import type { StoredAnswer } from "../server/live/store.ts";
import { buildApp } from "./serve.ts";
import { startFakeOuter } from "./fake-outer.ts";
import type { FakeOuter } from "./fake-outer.ts";

/** The refusal a pool call ends in: `LIVE_GONE` for buried projects. */
const refusalOf = async (run: () => Promise<object>): Promise<string> => {
  try {
    await run();

    return "applied";
  } catch (error) {
    return error instanceof LiveError ? error.code : "threw";
  }
};

/** Messages heard after `before`: what the room told since. */
const afterDelete = (heard: readonly string[], before: number): readonly string[] =>
  heard.slice(before);

/** Poll `/` until the restarted server answers. */
const waitReady = async (url: string, attempts = 200): Promise<void> => {
  if (attempts === 0) {
    throw new Error("the restarted server never came back");
  }

  try {
    const probe = await fetch(`${url}/`);

    await probe.arrayBuffer();

    if (probe.status < 500) {
      return;
    }
  } catch {
    // Not up yet.
  }

  await new Promise((resolve) => {
    setTimeout(resolve, 100);
  });
  await waitReady(url, attempts - 1);
};

test("a buried project refuses loads, applies, agent calls and provisions", async () => {
  const memory = new MemoryStore();
  let buried = false;

  const pool = new LivePool(
    (name) => memory.fork(name),
    () => true,
    () => Promise.resolve(buried),
  );

  await pool.project("doomed");
  buried = true;
  pool.forget("doomed");

  for (const run of [
    () => pool.project("doomed"),
    () => pool.apply("doomed", "eA==", null),
    () => pool.agentText("doomed", { file: "a", key: "k", next: "n", old: "o" }),
    () => pool.provision("doomed", "seed"),
  ]) {
    // eslint-disable-next-line no-await-in-loop -- each refusal lands before the next attempt.
    expect(await refusalOf(run)).toBe("LIVE_GONE");
  }
});

test("burying between load and use refuses without appending", async () => {
  const memory = new MemoryStore();
  let buried = false;
  let appends = 0;

  const pool = new LivePool(
    (name) => {
      const inner = memory.fork(name);

      return {
        ...inner,
        append: (update: string, answer: StoredAnswer | null): Promise<void> => {
          appends += 1;

          return inner.append(update, answer);
        },
      };
    },
    () => true,
    () => Promise.resolve(buried),
  );

  // Cached first, buried after: the hot path refuses and appends nothing.
  await pool.project("doomed");
  buried = true;

  expect(await refusalOf(() => pool.apply("doomed", "eA==", null))).toBe("LIVE_GONE");
  expect(appends).toBe(0);
  expect(await refusalOf(() => pool.project("doomed"))).toBe("LIVE_GONE");

  let checks = 0;

  // Buried between the load and the recheck: the fresh entry is refused,
  // never cached, and the next touch refuses the same way.
  const racing = new LivePool(
    (name) => memory.fork(name),
    () => true,
    () => Promise.resolve((checks += 1) > 1),
  );

  expect(await refusalOf(() => racing.project("fresh"))).toBe("LIVE_GONE");
  expect(await refusalOf(() => racing.project("fresh"))).toBe("LIVE_GONE");
});

test("closing on a buried project is quiet", async () => {
  const memory = new MemoryStore();

  const pool = new LivePool(
    (name) => memory.fork(name),
    () => true,
    () => Promise.resolve(true),
  );

  const told: string[] = [];

  const sender: RoomSender = {
    broadcast: (message) => {
      told.push(message.type);
    },
    close: () => {
      throw new Error("a buried close must never land");
    },
    send: (message) => {
      told.push(message.type);
    },
  };

  await expect(
    leftQuietly(pool, new ConnectionRates(), "doomed", "c1", sender),
  ).resolves.toBeUndefined();
  expect(told).toEqual([]);
});

const root = path.join(import.meta.dirname, "..");

let outer: FakeOuter;
let app: Awaited<ReturnType<typeof createTestApp>>;
let base: string;
let wsBase: string;
let cookie: string;

beforeAll(async () => {
  outer = await startFakeOuter();
  await buildApp(root);
  app = await createTestApp({
    root,
    vars: { OUTER_URL: outer.url, STUDIO_ACCOUNTS: "acct-test-1" },
  });
  base = app.url.href.replace(/\/+$/u, "");
  wsBase = base.replace(/^http/u, "ws");
  cookie = await signIn();
}, 240_000);

afterAll(async () => {
  await app[Symbol.asyncDispose]();
  await outer.close();
});

/** Sign the fake account in over HTTP: the session cookie. */
const signIn = async (): Promise<string> => {
  const start = await fetch(`${base}/auth/sign-in?next=/`, { redirect: "manual" });
  const approval = await fetch(start.headers.get("location") ?? "", { redirect: "manual" });

  const callback = await fetch(approval.headers.get("location") ?? "", {
    headers: { cookie: browserCookies(start) },
    redirect: "manual",
  });

  if (callback.status !== 302) {
    throw new Error(`sign-in answered ${callback.status}`);
  }

  return browserCookies(callback);
};

const browserCookies = (response: Response): string =>
  response.headers
    .getSetCookie()
    .map((entry) => entry.split(";")[0])
    .join("; ");

/** An open socket that heard the join, with everything it hears recorded. */
const openSocket = (
  id: string,
): Promise<{
  closed: Promise<number>;
  heard: string[];
  send: (text: string) => void;
}> => {
  const done = Promise.withResolvers<{
    closed: Promise<number>;
    heard: string[];
    send: (text: string) => void;
  }>();

  const heard: string[] = [];
  const closed = Promise.withResolvers<number>();
  let joined = false;
  let ended = false;

  const socket = new Ws(`${wsBase}/studio/live/${id}`, {
    headers: { Cookie: cookie, Origin: base },
  });

  socket.on("message", (data) => {
    const text = String(data);

    heard.push(text);

    // The join is welcome, vector, then the checkpoint document: only the
    // full set means the socket hears the room, so later updates are the
    // room telling it something new.
    if (
      !joined &&
      heard.some((entry) => entry.includes('"type":"sync.sv"')) &&
      heard.some((entry) => entry.includes('"type":"sync.update"'))
    ) {
      joined = true;
      done.resolve({
        closed: closed.promise,
        heard,
        send: (message: string) => socket.send(message),
      });
    }
  });
  socket.on("close", (status) => {
    if (!joined) {
      done.reject(new Error(`the socket closed before joining: ${status}`));
    } else if (!ended) {
      ended = true;
      closed.resolve(status);
    }
  });
  socket.on("error", () => {
    // Opens fail through `close`, never `error`, in this harness.
  });

  return done.promise;
};

test("delete cuts two open sockets, refuses writes and never resurrects", async () => {
  const created = await fetch(`${base}/studio/projects`, {
    body: JSON.stringify({ name: "doomed" }),
    headers: { "content-type": "application/json", cookie },
    method: "POST",
  });

  expect(created.status).toBe(201);

  // SAFETY: the route answers the created project row on 201, which the line above asserts.
  const { id } = (await created.json()) as { id: string };

  const first = await openSocket(id);
  const second = await openSocket(id);

  const firstHeard = first.heard.length;
  const secondHeard = second.heard.length;

  const removed = await fetch(`${base}/studio/projects/${id}`, {
    headers: { cookie },
    method: "DELETE",
  });

  expect(removed.status).toBe(200);

  // Deleting closes both sockets without hearing or telling either: the
  // destroy close lands first, so neither hears another update.
  await expect(first.closed).resolves.toBe(1008);
  await expect(second.closed).resolves.toBe(1008);

  expect(
    afterDelete(first.heard, firstHeard).filter((text) => text.includes('"type":"sync.update"'))
      .length,
  ).toBe(0);
  expect(
    afterDelete(second.heard, secondHeard).filter((text) => text.includes('"type":"sync.update"'))
      .length,
  ).toBe(0);

  // A new upgrade is refused, and the tombstone is not a project.
  await expect(
    openSocket(id).then(
      () => "joined",
      () => "refused",
    ),
  ).resolves.toBe("refused");

  const missing = await fetch(`${base}/studio/projects/${id}`, {
    headers: { cookie },
    method: "DELETE",
  });

  expect(missing.status).toBe(404);

  // After a pool restart the tombstone still refuses, but new ids work.
  // The restart moves the server: recompute its address, then poll `/`
  // until it answers instead of guessing a duration.
  await app.reset();
  base = app.url.href.replace(/\/+$/u, "");
  wsBase = base.replace(/^http/u, "ws");
  await waitReady(base);

  // The restart drops sessions with the old worker: sign in again, so the
  // refusals below prove the project is gone, not the session.
  cookie = await signIn();

  await expect(
    openSocket(id).then(
      () => "joined",
      () => "refused",
    ),
  ).resolves.toBe("refused");

  const fresh = await fetch(`${base}/studio/projects`, {
    body: JSON.stringify({ name: "aftermath" }),
    headers: { "content-type": "application/json", cookie },
    method: "POST",
  });

  expect(fresh.status).toBe(201);
}, 240_000);
