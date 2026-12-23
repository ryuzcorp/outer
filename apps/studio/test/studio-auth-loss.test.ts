import path from "node:path";

import { Schema } from "effect";
import { chromium } from "playwright";
import type { Browser, Page } from "playwright";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";
import { createTestApp } from "void/testing";

import { buildApp } from "./serve.ts";
import { startFakeOuter } from "./fake-outer.ts";
import type { FakeOuter } from "./fake-outer.ts";
import "./studio-probe.ts";

/**
 * The session dies under a working connection: the room cuts the socket
 * with 4001, the page stashes anything unconfirmed and reloads once, the
 * loader walks the sign-in trip, and the project comes back with the text
 * intact. A second test proves a synced page reloads with no stash.
 *
 * The worker runs in a Void test app with OUTER_URL and STUDIO_SECRET
 * as vars; the tab signs in through the fake Outer like a person would.
 * Echoes are severed both ways, so the typed text stays unconfirmed the
 * way typed text in the breath before the cut does; heartbeats still
 * flow, so the recheck fires and 4001 lands. The sign-in trip is a
 * redirect chain whose middles never commit, so the test watches the
 * callback response instead of waiting for its URL.
 */

const root = path.join(import.meta.dirname, "..");

/** The agent secret the worker and this suite share. */
const SECRET = "test-agent-secret-32-chars-minimum-ok";

let browser: Browser;
let outer: FakeOuter;
let app: Awaited<ReturnType<typeof createTestApp>>;
let base = "";

beforeAll(async () => {
  outer = await startFakeOuter();
  await buildApp(root);
  app = await createTestApp({
    root,
    vars: { OUTER_URL: outer.url, STUDIO_SECRET: SECRET },
  });
  base = app.url.href.replace(/\/+$/u, "");
  browser = await chromium.launch();
}, 300_000);

afterAll(async () => {
  await browser?.close();
  await app?.[Symbol.asyncDispose]();
  await outer?.close();
});

const signIn = async (page: Page): Promise<void> => {
  await page.goto(`${base}/auth/sign-in?next=/`);
  await page.waitForURL(`${base}/`, { timeout: 60_000 });
};

const provision = async (page: Page, name: string): Promise<string> => {
  // The browser holds the session; node reuses its cookies, so the
  // worker sees the same account the tab signed in as.
  const jar = await page.context().cookies();
  const cookies = jar.map((cookie) => `${cookie.name}=${cookie.value}`).join("; ");

  const response = await fetch(`${base}/studio/projects`, {
    body: JSON.stringify({ name }),
    headers: { "content-type": "application/json", cookie: cookies },
    method: "POST",
  });

  if (!response.ok) {
    throw new Error(`provisioning ${name} answered ${response.status}`);
  }

  return decodeProvisioned(await response.json()).id;
};

const decodeProvisioned = Schema.decodeUnknownSync(Schema.Struct({ id: Schema.String }));
const decodeRead = Schema.decodeUnknownSync(Schema.Struct({ value: Schema.Unknown }));

/** Read the room's copy of a file through Outer's agent endpoint. */
const agentReadText = async (id: string, file: string, key: string): Promise<string> => {
  const response = await fetch(`${base}/agent`, {
    body: JSON.stringify({ account_id: "acct-test-1", args: [id, file], key, name: "read" }),
    headers: { authorization: `Bearer ${SECRET}`, "content-type": "application/json" },
    method: "POST",
  });

  if (!response.ok) {
    throw new Error(`agent read answered ${response.status}`);
  }

  return String(decodeRead(await response.json()).value);
};

/**
 * Read after a landing that may still be settling: a second navigation
 * (another cut, another trip) destroys the context mid-read, so retry
 * until the page stays put.
 */
const readStash = async (page: Page, id: string): Promise<string | null> => {
  for (let attempt = 0; ; attempt += 1) {
    try {
      // eslint-disable-next-line no-await-in-loop -- settles one navigation at a time.
      return await page.evaluate(
        (pid) => window.sessionStorage.getItem(`studio.unsent.${pid}`),
        id,
      );
    } catch {
      if (attempt >= 5) {
        throw new Error("the page kept navigating instead of settling");
      }

      // eslint-disable-next-line no-await-in-loop -- settles one navigation at a time.
      await page.waitForTimeout(2000);
    }
  }
};

const openProject = async (page: Page, id: string): Promise<void> => {
  await page.goto(`${base}/p/${id}`, { waitUntil: "load" });
  await page.waitForSelector("[data-studio]");
  await page.waitForFunction(
    () => window.__studio && window.__studio.state().manifest.artboards.length > 0,
    null,
    { timeout: 120_000 },
  );
};

const tokenOf = async (page: Page): Promise<string> => {
  const jar = await page.context().cookies();
  const raw = jar.find((cookie) => cookie.name === "studio_session")?.value;

  if (raw === undefined) {
    throw new Error("no session cookie");
  }

  return decodeToken(JSON.parse(decodeURIComponent(raw)));
};

const decodeToken = Schema.decodeUnknownSync(Schema.String);

const isSyncUpdate = (message: string | Buffer): boolean =>
  message.toString().includes('"sync.update"');

/**
 * Sever echoes both ways once armed, so the next edit stays unconfirmed.
 * WebSocket routes cannot be removed again, so disarming flips the flag:
 * the route stays installed but forwards everything.
 */
const severEchoes = async (page: Page): Promise<{ arm: () => void; disarm: () => void }> => {
  let severed = false;

  await page.routeWebSocket(/\/studio\/live\//u, (ws) => {
    const server = ws.connectToServer();

    ws.onMessage((message) => {
      if (!severed || !isSyncUpdate(message)) {
        server.send(message);
      }
    });
    server.onMessage((message) => {
      if (!severed || !isSyncUpdate(message)) {
        ws.send(message);
      }
    });
  });

  return {
    arm: () => {
      severed = true;
    },
    disarm: () => {
      severed = false;
    },
  };
};

test("revoking the session ends at sign-in, signing back in returns with unsent text intact", async () => {
  const context = await browser.newContext({ viewport: { height: 900, width: 1440 } });
  const page = await context.newPage();

  try {
    await signIn(page);
    const id = await provision(page, `auth-loss-${Date.now().toString(36)}`);

    // Registered before the project socket opens, so the socket goes
    // through it; forwarding until armed.
    const echo = await severEchoes(page);

    await openProject(page, id);

    // A first edit syncs normally; the severed one never reaches the
    // room, so only the stash can bring it back.
    const synced = `synced-${Date.now().toString(36)}`;
    await page.evaluate((text) => {
      window.__studio.text([
        { end: 0, file: "pages/landing.tsx", insert: `/* ${text} */\n`, start: 0 },
      ]);
    }, synced);
    await page.waitForFunction(
      (text) =>
        window.__studio &&
        [...window.__studio.state().files.values()].some(
          (file) => !(file instanceof Uint8Array) && file.includes(text),
        ),
      synced,
      { timeout: 60_000 },
    );

    // Only arm once the room holds the synced edit: otherwise its echo
    // is still in flight and the stash would miss its structs.
    const syncedDeadline = Date.now() + 60_000;
    let roomText = "";

    while (!roomText.includes(synced) && Date.now() < syncedDeadline) {
      // eslint-disable-next-line no-await-in-loop -- polls the room until the edit lands.
      await new Promise<void>((resolve) => {
        setTimeout(resolve, 1000);
      });
      // eslint-disable-next-line no-await-in-loop -- polls the room until the edit lands.
      roomText = await agentReadText(id, "pages/landing.tsx", `sync-check-${Date.now()}`);
    }

    expect(roomText).toContain(synced);
    echo.arm();
    const marker = `unsent-${Date.now().toString(36)}`;

    await page.evaluate((text) => {
      window.__studio.text([
        { end: 0, file: "pages/landing.tsx", insert: `/* ${text} */\n`, start: 0 },
      ]);
    }, marker);

    // The room never sees the severed edit: only the stash can bring
    // it back.
    expect(await agentReadText(id, "pages/landing.tsx", "sever-check")).not.toContain(marker);

    // The token dies: the room cuts the socket within about a minute.
    // The reload's own request disarms before any response: the trip
    // back boots on a clean socket.
    const reloaded = page.waitForRequest(
      (request) =>
        request.url().startsWith(`${base}/p/${id}`) &&
        request.method() === "GET" &&
        request.resourceType() === "document",
      { timeout: 180_000 },
    );

    const trip = page.waitForResponse(/\/auth\/callback\?code=/u, { timeout: 180_000 });

    outer.switches.revoked.add(await tokenOf(page));
    await reloaded;
    echo.disarm();
    await trip;

    // The trip signs straight back in and lands on the same project.
    await page.waitForURL(`${base}/p/${id}`, { timeout: 60_000 });
    await page.waitForSelector("[data-studio]");

    // The synced edit rides the normal sync; the marker only the stash.
    // A timeout here means the fresh socket never got server state.
    await page.waitForFunction(
      (text) =>
        window.__studio &&
        [...window.__studio.state().files.values()].some(
          (file) => !(file instanceof Uint8Array) && file.includes(text),
        ),
      synced,
      { timeout: 60_000 },
    );

    // The boot applies the stash once and drops it.
    await page.waitForFunction(
      (text) =>
        window.__studio &&
        [...window.__studio.state().files.values()].some(
          (file) => !(file instanceof Uint8Array) && file.includes(text),
        ),
      marker,
      { timeout: 60_000 },
    );

    expect(await readStash(page, id)).toBe(null);

    const note = await page.evaluate(() => window.__studio.note());

    expect(note).not.toContain("did not apply");

    // No loop: the page stays put.
    let loads = 0;
    page.on("load", () => {
      loads += 1;
    });
    await page.waitForTimeout(10_000);

    expect(page.url()).toBe(`${base}/p/${id}`);
    expect(loads).toBe(0);
  } finally {
    await context.close();
  }
}, 300_000);

test("a synced page reloads through sign-in with no stash", async () => {
  const context = await browser.newContext({ viewport: { height: 900, width: 1440 } });
  const page = await context.newPage();

  try {
    await signIn(page);
    const id = await provision(page, `auth-clean-${Date.now().toString(36)}`);
    await openProject(page, id);

    const trip = page.waitForResponse(/\/auth\/callback\?code=/u, { timeout: 180_000 });

    outer.switches.revoked.add(await tokenOf(page));
    await trip;
    await page.waitForURL(`${base}/p/${id}`, { timeout: 60_000 });

    expect(await readStash(page, id)).toBe(null);
  } finally {
    await context.close();
  }
}, 300_000);
