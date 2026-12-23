/**
 * The live socket against a built worker with a fake Outer: revoking
 * the token closes the open socket within about a minute, the next page
 * load goes back to Outer, and an Outer outage meanwhile neither closes
 * the socket nor signs the browser out.
 *
 * Real minutes by design: the room reproves a used connection at most
 * once a minute and the verifier cache holds a good answer for a minute,
 * both on the platform clock inside the worker isolate, which no fake
 * timer in this process can move.
 */
import { createHash, randomBytes } from "node:crypto";
import path from "node:path";

import { afterAll, beforeAll, expect, test } from "vite-plus/test";
import Ws from "ws";

import { tokenCookie } from "../server/auth.ts";
import { buildApp } from "./serve.ts";
import { startFakeOuter } from "./fake-outer.ts";
import type { FakeOuter } from "./fake-outer.ts";
import { createTestApp } from "void/testing";

let outer: FakeOuter;
let app: Awaited<ReturnType<typeof createTestApp>>;
let base: string;

beforeAll(async () => {
  outer = await startFakeOuter();
  await buildApp(path.join(import.meta.dirname, ".."));
  app = await createTestApp({
    root: path.join(import.meta.dirname, ".."),
    vars: { OUTER_URL: outer.url },
  });
  base = app.url.href.replace(/\/+$/u, "");
}, 240_000);

afterAll(async () => {
  await app[Symbol.asyncDispose]();
  await outer.close();
});

const danceToken = async (): Promise<string> => {
  const verifier = randomBytes(32).toString("base64url");
  const challenge = createHash("sha256").update(verifier).digest("base64url");

  const approval = await fetch(
    `${outer.url}/oauth/authorize?${new URLSearchParams({
      client_id: `${base}/oauth/client.json`,
      code_challenge: challenge,
      code_challenge_method: "S256",
      redirect_uri: `${base}/auth/callback`,
      resource: base,
      response_type: "code",
      scope: "studio",
      state: "recheck",
    })}`,
    { redirect: "manual" },
  );

  const back = new URL(approval.headers.get("location") ?? "");

  const traded = await fetch(`${outer.url}/oauth/token`, {
    body: new URLSearchParams({
      client_id: `${base}/oauth/client.json`,
      code: back.searchParams.get("code") ?? "",
      code_verifier: verifier,
      grant_type: "authorization_code",
      redirect_uri: `${base}/auth/callback`,
    }),
    headers: { "content-type": "application/x-www-form-urlencoded" },
    method: "POST",
  });

  // SAFETY: the fake answers `{ access_token }` on a 2xx trade.
  return ((await traded.json()) as { access_token: string }).access_token;
};

const cookieFor = (token: string): string =>
  tokenCookie(new URL(base).origin, token, 3600).split(";")[0] ?? "";

const createProject = async (cookie: string): Promise<string> => {
  const response = await fetch(`${base}/studio/projects`, {
    body: JSON.stringify({ name: "recheck" }),
    headers: { "content-type": "application/json", cookie },
    method: "POST",
  });

  expect(response.status).toBe(201);

  // SAFETY: the create route answers the project row on success.
  return ((await response.json()) as { id: string }).id;
};

const openSocket = (id: string, cookie: string): Promise<Ws> => {
  const { promise, reject, resolve } = Promise.withResolvers<Ws>();

  const socket = new Ws(`${base.replace(/^http/u, "ws")}/studio/live/${id}`, {
    headers: { cookie, origin: new URL(base).origin },
  });

  socket.once("open", () => resolve(socket));
  socket.once("error", reject);

  return promise;
};

const closedCode = (socket: Ws, timeoutMs: number): Promise<number> => {
  const { promise, resolve } = Promise.withResolvers<number>();
  const timer = setTimeout(() => resolve(-1), timeoutMs);
  socket.once("close", (code: number) => {
    clearTimeout(timer);
    resolve(code);
  });

  return promise;
};

/**
 * Keep the socket speaking like a tab: the room reproves whoever speaks,
 * at most once a minute, so heartbeats are what carry each recheck.
 */
const heartbeat = (socket: Ws): (() => void) => {
  const beat = setInterval(() => {
    if (socket.readyState === Ws.OPEN) {
      socket.send(JSON.stringify({ selection: null, type: "presence.set" }));
    }
  }, 20_000);

  return () => clearInterval(beat);
};

test("revoking the token closes the open socket, the next page load goes to Outer", async () => {
  const token = await danceToken();
  const cookie = cookieFor(token);
  const id = await createProject(cookie);
  const socket = await openSocket(id, cookie);
  const stop = heartbeat(socket);

  // Revoke mid-socket: the room reproves at most once a minute, so the
  // next beat finds the 401 and cuts the connection.
  outer.switches.revoked.add(token);

  const code = await closedCode(socket, 90_000);
  stop();

  expect(code).toBe(4001);

  // The next page load goes back to Outer instead of opening.
  const page = await fetch(`${base}/p/${id}`, {
    headers: { cookie },
    redirect: "manual",
  });

  expect(page.status).toBe(302);
  expect(page.headers.get("location")).toContain("/auth/sign-in?next=");
}, 180_000);

test("an Outer outage meanwhile neither closes the socket nor signs out", async () => {
  const token = await danceToken();
  const cookie = cookieFor(token);
  const id = await createProject(cookie);
  const socket = await openSocket(id, cookie);
  const stop = heartbeat(socket);
  const closing = closedCode(socket, 90_000);

  // Outer goes down after the socket proved: the room keeps the last
  // good answer through the bounded grace instead of cutting.
  outer.switches.accountError = true;

  try {
    await new Promise<void>((resolve) => {
      setTimeout(resolve, 70_000);
    });

    expect(socket.readyState).toBe(Ws.OPEN);

    // The page load 503s: trouble, never a sign-out.
    const page = await fetch(`${base}/`, {
      headers: { cookie },
      redirect: "manual",
    });

    expect(page.status).toBe(503);
  } finally {
    outer.switches.accountError = false;
  }

  const code = await closing;
  stop();

  expect(code).toBe(-1);
  socket.close();
}, 180_000);
