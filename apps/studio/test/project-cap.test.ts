/**
 * The cap of 100 projects holds under concurrent creates: one atomic
 * `INSERT ... SELECT ... WHERE count < 100`. 95 sequential creates land,
 * then 10 parallel ones split exactly 5 and 5, and one more is refused.
 */
import path from "node:path";

import { afterAll, beforeAll, expect, test } from "vite-plus/test";
import { createTestApp } from "void/testing";

import { buildApp } from "./serve.ts";
import { startFakeOuter } from "./fake-outer.ts";
import type { FakeOuter } from "./fake-outer.ts";

const root = path.join(import.meta.dirname, "..");

let outer: FakeOuter;
let app: Awaited<ReturnType<typeof createTestApp>>;
let base: string;
let cookie: string;

beforeAll(async () => {
  outer = await startFakeOuter();
  await buildApp(root);
  app = await createTestApp({
    root,
    vars: { OUTER_URL: outer.url, STUDIO_ACCOUNTS: "acct-test-1" },
  });
  base = app.url.href.replace(/\/+$/u, "");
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

const create = (name: string): Promise<Response> =>
  fetch(`${base}/studio/projects`, {
    body: JSON.stringify({ name }),
    headers: { "content-type": "application/json", cookie },
    method: "POST",
  });

test("95 sequential creates land, then 10 parallel ones split 5 and 5", async () => {
  for (let index = 0; index < 95; index += 1) {
    // eslint-disable-next-line no-await-in-loop -- the 95 rows land one at a time, in order.
    const answer = await create(`bulk-${index}`);

    expect(answer.status).toBe(201);
  }

  const raced = await Promise.all(
    Array.from({ length: 10 }, (_, index) => create(`race-${index}`)),
  );

  const statuses = raced.map((answer) => answer.status).toSorted();

  expect(statuses).toEqual([201, 201, 201, 201, 201, 403, 403, 403, 403, 403]);

  const oneMore = await create("one too many");

  expect(oneMore.status).toBe(403);
}, 240_000);
