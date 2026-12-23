import { createHash, randomBytes } from "node:crypto";
import { connect, createServer } from "node:net";
import type { Server, Socket } from "node:net";
import { writeFileSync } from "node:fs";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

import type { JsonValue } from "areia/live";
import type { FileContent } from "areia/project";
import { Schema } from "effect";
import { chromium } from "playwright";
import type { Browser, BrowserContext, Page } from "playwright";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";
import { createTestApp } from "void/testing";

import { readProjectContent } from "../server/live/mcp.ts";
import { buildApp } from "./serve.ts";
import { startFakeOuter } from "./fake-outer.ts";
import type { FakeOuter } from "./fake-outer.ts";
import "./studio-probe.ts";

/**
 * Two tabs and one MCP agent against a built worker with live projects:
 * person edits, drags, agent edits, an agent-added artboard, a kill and
 * restart in between, a broken file and its repair, undo per person and
 * undo-the-agent, presence, the reconnecting line and an open text editor
 * that survives an agent edit of the same file. At the end both tabs, the
 * server and the exported files are identical.
 *
 * The worker runs in a Void test app with OUTER_URL and STUDIO_ACCOUNTS
 * as vars; both tabs sign in through the fake Outer like a person would,
 * and the agent uses an Outer token danced straight from the fake. A
 * fixed-port TCP proxy stands between the tabs and the worker so the
 * kill test can restart the worker (the test app moves to a new URL on
 * reset) while the tabs keep their origin and reconnect.
 */

const root = path.join(import.meta.dirname, "..");
const PROXY_PORT = 5341;

// Unique per suite run, so one worker's storage never meets another run's
// leftovers (the test app starts fresh per run anyway).
const RUN = Date.now().toString(36);
const PROJECT = `studio-live-${RUN}`;
const LATENCY_EDITS = 30;

let browser: Browser;
let outer: FakeOuter;
let app: Awaited<ReturnType<typeof createTestApp>>;
let ctxA: BrowserContext;
let ctxB: BrowserContext;
let pageA: Page;
let pageB: Page;
const problems: string[] = [];

/** The proxy target, repointed at the worker's current URL after a reset. */
let upstream = new URL("http://127.0.0.1:9");

// Localhost, not 127.0.0.1: artboard frames pool under *.localhost, and
// only that hostname keeps them on the proxy instead of outer.now.
const base = (): string => `http://localhost:${PROXY_PORT}`;

beforeAll(async () => {
  outer = await startFakeOuter();
  await buildApp(root);
  app = await createTestApp({
    root,
    vars: { OUTER_URL: outer.url, STUDIO_ACCOUNTS: "acct-test-1" },
  });
  upstream = new URL(app.url.href);
  await listenProxy();
  browser = await chromium.launch();
  ctxA = await browser.newContext({ viewport: { height: 1080, width: 1920 } });
  ctxB = await browser.newContext({ viewport: { height: 1080, width: 1920 } });
  pageA = await ctxA.newPage();
  pageB = await ctxB.newPage();
  pageA.on("pageerror", (error) => problems.push(`A: ${error.message}`));
  pageB.on("pageerror", (error) => problems.push(`B: ${error.message}`));
  await signIn(pageA);
  await signIn(pageB);
}, 240_000);

afterAll(async () => {
  await browser?.close();
  stopProxy();
  await app?.[Symbol.asyncDispose]();
  await outer?.close();
});

/** A blind TCP proxy at a fixed port, so a worker restart keeps the tabs' origin. */
let proxy: Server | null = null;
const proxySockets = new Set<Socket>();

const listenProxy = (): Promise<void> => {
  proxy = createServer((socket) => {
    proxySockets.add(socket);
    socket.on("close", () => proxySockets.delete(socket));
    socket.on("error", () => proxySockets.delete(socket));

    const target = upstream;

    const upstreamSocket = connect({ host: target.hostname, port: Number(target.port) }, () => {
      socket.pipe(upstreamSocket);
      upstreamSocket.pipe(socket);
    });

    upstreamSocket.on("error", () => socket.destroy());
    socket.on("error", () => upstreamSocket.destroy());
  });

  return new Promise<void>((resolve) => {
    proxy?.listen(PROXY_PORT, "localhost", resolve);
  });
};

const stopProxy = (): void => {
  for (const socket of proxySockets) {
    socket.destroy();
  }

  proxySockets.clear();
  proxy?.close();
  proxy = null;
};

/** Drop every proxied connection at once: from the tabs' side the server died. */
const dropProxyConnections = (): void => {
  for (const socket of proxySockets) {
    socket.destroy();
  }

  proxySockets.clear();
};

const signIn = async (page: Page): Promise<void> => {
  await page.goto(`${base()}/auth/sign-in?next=/`);
  await page.waitForURL(`${base()}/`, { timeout: 60_000 });
};

const Provisioned = Schema.Struct({ id: Schema.String });

const decodeProvisioned = Schema.decodeUnknownSync(Provisioned);

const provision = async (page: Page, name: string): Promise<string> => {
  // The browser holds the session; node reuses its cookies, so the
  // worker sees the same account the tabs signed in as.
  const jar = await page.context().cookies();
  const cookies = jar.map((cookie) => `${cookie.name}=${cookie.value}`).join("; ");

  const response = await fetch(`${base()}/studio/projects`, {
    body: JSON.stringify({ name }),
    headers: { "content-type": "application/json", cookie: cookies },
    method: "POST",
  });

  if (!response.ok) {
    throw new Error(`provisioning ${name} answered ${response.status}`);
  }

  return decodeProvisioned(await response.json()).id;
};

const Granted = Schema.Struct({ access_token: Schema.String });

const decodeGranted = Schema.decodeUnknownSync(Granted);

/** An Outer token for the MCP resource, danced straight from the fake. */
const studioToken = async (): Promise<string> => {
  const verifier = randomBytes(32).toString("base64url");
  const challenge = createHash("sha256").update(verifier).digest("base64url");
  const redirectUri = "http://127.0.0.1:9/unused";

  const approval = await fetch(
    `${outer.url}/oauth/authorize?${new URLSearchParams({
      client_id: `${base()}/oauth/client.json`,
      code_challenge: challenge,
      code_challenge_method: "S256",
      redirect_uri: redirectUri,
      resource: `${base()}/mcp`,
      response_type: "code",
      scope: "studio",
      state: "livetest",
    })}`,
    { redirect: "manual" },
  );

  const code = new URL(approval.headers.get("location") ?? "").searchParams.get("code");

  if (code === null) {
    throw new Error("the fake Outer approved nothing");
  }

  const traded = await fetch(`${outer.url}/oauth/token`, {
    body: new URLSearchParams({
      client_id: `${base()}/oauth/client.json`,
      code,
      code_verifier: verifier,
      grant_type: "authorization_code",
      redirect_uri: redirectUri,
    }),
    headers: { "content-type": "application/x-www-form-urlencoded" },
    method: "POST",
  });

  if (!traded.ok) {
    throw new Error(`the token trade answered ${traded.status}`);
  }

  const granted: unknown = await traded.json();

  return decodeGranted(granted).access_token;
};

let rpcId = 0;

const McpText = Schema.Struct({
  result: Schema.Struct({
    content: Schema.Array(
      Schema.Struct({
        text: Schema.optional(Schema.String),
        type: Schema.String,
      }),
    ),
    isError: Schema.optional(Schema.Boolean),
  }),
});

const decodeMcp = Schema.decodeUnknownSync(McpText);

const McpShot = Schema.Struct({
  result: Schema.Struct({
    content: Schema.Array(
      Schema.Struct({
        data: Schema.optional(Schema.String),
        text: Schema.optional(Schema.String),
        type: Schema.String,
      }),
    ),
  }),
});

const decodeShot = Schema.decodeUnknownSync(McpShot);

const tool = async (
  project: string,
  token: string,
  name: string,
  toolArgs: Record<string, JsonValue>,
): Promise<string> => {
  const response = await fetch(`${base()}/mcp`, {
    body: JSON.stringify({
      id: (rpcId += 1),
      jsonrpc: "2.0",
      method: "tools/call",
      params: { arguments: { ...toolArgs, project }, name },
    }),
    headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
    method: "POST",
  });

  const decoded = decodeMcp(await response.json());
  const [first] = decoded.result.content;

  expect(decoded.result.isError ?? false).toBe(false);

  return first?.text ?? "";
};

const openTab = async (page: Page, id: string): Promise<void> => {
  await page.goto(`${base()}/p/${id}`, { waitUntil: "load" });
  await page.waitForSelector("[data-studio]");
  await page.waitForFunction(
    () => window.__studio && window.__studio.state().manifest.artboards.length > 0,
    null,
    { timeout: 120_000 },
  );
  await page.waitForFunction(
    () => window.__studio && [...window.__studio.hosts.keys()].length > 0,
    null,
    { timeout: 120_000 },
  );
};

const filesOf = (page: Page): Promise<[string, FileContent][]> =>
  // SAFETY: the probe returns the store's live file map, keyed by path.
  page.evaluate(() => [...window.__studio.state().files.entries()] as [string, FileContent][]);

/** File bytes as comparable text: source verbatim, binary by length. */
const fileText = (content: FileContent): string =>
  content instanceof Uint8Array ? `bytes:${String(content.byteLength)}` : content;

const fileTexts = (entries: readonly (readonly [string, FileContent])[]): [string, string][] =>
  entries.map(([filePath, content]) => [filePath, fileText(content)]);

const frameText = (page: Page, id: string): Promise<string | null> =>
  page
    .frameLocator(`[data-artboard="${id}"] iframe[title]`)
    .locator("body")
    .evaluate((body) => body.textContent)
    .catch(() => null);

const awaitFrameText = async (page: Page, id: string, want: string): Promise<void> => {
  const deadline = Date.now() + 60_000;

  for (;;) {
    // eslint-disable-next-line no-await-in-loop -- polls frame pixels until the want lands.
    const text = await frameText(page, id);

    if (text !== null && text.includes(want)) {
      return;
    }

    if (Date.now() > deadline) {
      throw new Error(`frame ${id} never showed ${want}`);
    }

    // eslint-disable-next-line no-await-in-loop -- paced pixel poll, not a batch.
    await sleep(500);
  }
};

test("two tabs share one live project, and presence sees both", async () => {
  const token = await studioToken();
  const id = await provision(pageA, PROJECT);

  await openTab(pageA, id);
  await openTab(pageB, id);

  const manifestA = await pageA.evaluate(() => window.__studio.state().manifest.artboards.length);
  const manifestB = await pageB.evaluate(() => window.__studio.state().manifest.artboards.length);

  expect(manifestA).toBeGreaterThan(0);
  expect(manifestB).toBe(manifestA);

  await pageA.evaluate((artboard) => window.__studio.select(artboard), "pricing");

  await pageB.waitForFunction(
    () =>
      window.__studio
        .presence()
        .some((entry) => JSON.stringify(entry.selection).includes("pricing")),
    null,
    { timeout: 60_000 },
  );

  // Each tab sees only the other tab: its own entry never comes back.
  const seenA = await pageA.evaluate(() => ({
    mine: window.__studio.connectionId(),
    presence: window.__studio.presence(),
  }));

  const seenB = await pageB.evaluate(() => ({
    mine: window.__studio.connectionId(),
    presence: window.__studio.presence(),
  }));

  expect(seenA.mine).not.toBeNull();
  expect(seenB.mine).not.toBeNull();
  expect(seenA.mine).not.toBe(seenB.mine);
  expect(seenA.presence.length).toBe(1);
  expect(seenB.presence.length).toBe(1);
  expect(seenA.presence[0]?.connection).toBe(seenB.mine);
  expect(seenB.presence[0]?.connection).toBe(seenA.mine);
  expect(seenB.presence[0]?.selection).toEqual({ artboard: "pricing" });

  // The agent sees the same canvas the tabs share.
  const canvas = await tool(id, token, "get_canvas", {});
  expect(canvas).toContain("pricing");

  await pageB.screenshot({ path: "/tmp/live-presence.png" });
}, 240_000);

test("every guest on one artboard stays readable, never your own", async () => {
  const id = await provision(pageA, `${PROJECT}-guests`);
  const token = await studioToken();

  await openTab(pageA, id);
  await openTab(pageB, id);

  await pageA.evaluate((artboard) => window.__studio.select(artboard), "landing");
  await pageB.evaluate((artboard) => window.__studio.select(artboard), "landing");

  // The agent touches the landing file, so its presence joins the board.
  // The next selection announcement carries the fresh list to both tabs.
  await tool(id, token, "edit_artboard", {
    file: "pages/landing.tsx",
    new: "Shipping software across the outer fjords",
    old: "Shipping software across the fjords",
  });
  await pageA.evaluate((artboard) => window.__studio.select(artboard), "landing");

  await pageB.waitForFunction(() => window.__studio.presence().length === 2, null, {
    timeout: 60_000,
  });

  const seenA = await pageA.evaluate(() => ({
    mine: window.__studio.connectionId(),
    presence: window.__studio.presence(),
  }));

  const seenB = await pageB.evaluate(() => ({
    mine: window.__studio.connectionId(),
    presence: window.__studio.presence(),
  }));

  for (const seen of [seenA, seenB]) {
    expect(seen.presence.length).toBe(2);
    expect(seen.presence.some((entry) => entry.connection === seen.mine)).toBe(false);
    expect(seen.presence.some((entry) => entry.author === "agent")).toBe(true);
  }

  // Both names survive on the board's label: one outline, every guest.
  const authors = seenA.presence.map((entry) => entry.author).toSorted();

  expect(authors.length).toBe(2);

  // The label paints a render behind the atoms: wait for it to catch up.
  await pageA.waitForFunction(
    (names) => {
      const label =
        document.querySelector('[data-artboard="landing"] [data-presence]')?.textContent ?? "";

      return names.every((name) => label.includes(name));
    },
    authors,
    { timeout: 60_000 },
  );

  const labelA = await pageA.evaluate(
    () => document.querySelector('[data-artboard="landing"] [data-presence]')?.textContent ?? null,
  );

  expect(labelA).toContain(authors[0]);
  expect(labelA).toContain(authors[1]);
}, 240_000);

test("a person text edit and drag reach the other tab", async () => {
  const id = await provision(pageA, `${PROJECT}-move`);

  await openTab(pageA, id);
  await openTab(pageB, id);

  const from = "Shipping software across the fjords";
  const insert = "Shipping software across the outer fjords";

  await pageA.evaluate(
    ({ fromText, insertText }) => {
      const studio = window.__studio;
      const file = "pages/landing.tsx";
      const source = String(studio.state().files.get(file));
      const start = source.indexOf(fromText);

      if (start === -1) {
        throw new Error("anchor gone");
      }

      studio.text([{ end: start + fromText.length, file, insert: insertText, start }]);
    },
    { fromText: from, insertText: insert },
  );

  await pageB.waitForFunction(
    (want) => String(window.__studio.state().files.get("pages/landing.tsx")).includes(want),
    insert,
    {
      timeout: 60_000,
    },
  );
  await awaitFrameText(pageB, "landing", insert);

  await pageA.evaluate(() => window.__studio.move("landing", -800, -600));

  await pageB.waitForFunction(
    () =>
      window.__studio.state().manifest.artboards.find((board) => board.id === "landing")?.x ===
      -800,
    null,
    { timeout: 60_000 },
  );
}, 240_000);

test("thirty agent edits land on pixels; latency p50 and p95", async () => {
  const token = await studioToken();
  const id = await provision(pageA, `${PROJECT}-latency`);

  await openTab(pageA, id);
  await openTab(pageB, id);

  const file = "pages/landing.tsx";

  const source = await pageA.evaluate(
    (filePath) => String(window.__studio.state().files.get(filePath)),
    file,
  );

  const from = "Shipping software across the fjords";

  expect(source.includes(from)).toBe(true);

  await tool(id, token, "edit_artboard", {
    file,
    new: "Latency marks the fjords LM-00.",
    old: from,
  });

  const samples: number[] = [];

  for (let round = 0; round < LATENCY_EDITS; round += 1) {
    const want = `LM-${String(round).padStart(2, "0")}.`;
    const next = `LM-${String(round + 1).padStart(2, "0")}.`;

    // eslint-disable-next-line no-await-in-loop -- sequential edits: each builds on the previous one's text.
    const started = Date.now();

    // eslint-disable-next-line no-await-in-loop -- the round trip is the measurement.
    await tool(id, token, "edit_artboard", { file, new: next, old: want });

    // eslint-disable-next-line no-await-in-loop -- pixels land after the tool answers.
    await awaitFrameText(pageA, "landing", next);

    samples.push(Date.now() - started);
  }

  samples.sort((a, b) => a - b);

  const p50 = samples[Math.floor(samples.length / 2)] ?? 0;
  const p95 = samples[Math.min(samples.length - 1, Math.floor(samples.length * 0.95))] ?? 0;

  writeFileSync("/tmp/studio-live-latency.json", JSON.stringify({ edits: samples, p50, p95 }));

  expect(samples.length).toBe(LATENCY_EDITS);
  expect(p95).toBeLessThan(30_000);

  await pageB.waitForFunction(
    (want) => String(window.__studio.state().files.get("pages/landing.tsx")).includes(want),
    `LM-${String(LATENCY_EDITS).padStart(2, "0")}.`,
    { timeout: 60_000 },
  );
}, 600_000);

test("an agent artboard appears on both tabs", async () => {
  const token = await studioToken();
  const id = await provision(pageA, `${PROJECT}-board`);

  await openTab(pageA, id);
  await openTab(pageB, id);

  await tool(id, token, "edit_artboard", {
    create: "export default function Agent() {\n  return <main><h1>Agent board</h1></main>;\n}",
    file: "pages/agent.tsx",
  });

  await tool(id, token, "update_canvas", {
    ops: [
      {
        file: "pages/agent.tsx",
        height: 400,
        id: "agent",
        name: "Agent",
        op: "add",
        width: 600,
        x: 0,
        y: 1100,
      },
    ],
  });

  for (const page of [pageA, pageB]) {
    // eslint-disable-next-line no-await-in-loop -- tabs converge one at a time.
    await page.waitForFunction(
      () => window.__studio.state().manifest.artboards.some((board) => board.id === "agent"),
      null,
      { timeout: 60_000 },
    );
  }

  // Nobody touched it on this tab, so it shows as a picture; going there
  // brings it to life.
  for (const page of [pageA, pageB]) {
    // eslint-disable-next-line no-await-in-loop -- one tab at a time.
    await page.waitForFunction(() => window.__studio.shots().has("agent"), null, {
      timeout: 10_000,
    });
    // eslint-disable-next-line no-await-in-loop -- as above.
    await page.evaluate(() => window.__studio.center("agent"));
    // eslint-disable-next-line no-await-in-loop -- as above.
    await awaitFrameText(page, "agent", "Agent board");
  }
}, 240_000);

test("a broken file keeps the last good version and says so, then repairs", async () => {
  const token = await studioToken();
  const id = await provision(pageA, `${PROJECT}-broken`);

  await openTab(pageA, id);
  await openTab(pageB, id);

  const before = "Shipping software across the fjords";

  await awaitFrameText(pageA, "landing", before);

  await pageA.evaluate(() => {
    const studio = window.__studio;
    const file = "pages/landing.tsx";

    studio.text([
      {
        end: String(studio.state().files.get(file)).length,
        file,
        insert: "export default (",
        start: 0,
      },
    ]);
  });

  await pageA.waitForFunction(() => window.__studio.note().includes("pages/landing.tsx"), null, {
    timeout: 60_000,
  });
  await pageB.waitForFunction(() => window.__studio.note().includes("pages/landing.tsx"), null, {
    timeout: 60_000,
  });

  // The file names itself once, with the line and the last working canvas.
  const note = await pageA.evaluate(() => window.__studio.note());

  expect(note).toBe(
    "pages/landing.tsx has an error on line 1: Unexpected token. The canvas shows its last working version.",
  );

  // The canvas keeps showing the last version that compiled.
  await awaitFrameText(pageA, "landing", before);
  await pageB.screenshot({ path: "/tmp/live-broken.png" });

  await tool(id, token, "edit_artboard", {
    file: "pages/landing.tsx",
    new: "export default function Landing() {\n  return <main><h1>Repaired fjords</h1></main>;\n}",
    old: "export default (",
  });

  await pageA.waitForFunction(() => window.__studio.note() === "", null, { timeout: 60_000 });
  await awaitFrameText(pageA, "landing", "Repaired fjords");
  await awaitFrameText(pageB, "landing", "Repaired fjords");
}, 240_000);

test("the server dies and comes back; tabs recover by signing in again", async () => {
  const id = await provision(pageA, `${PROJECT}-kill`);

  await openTab(pageA, id);
  await openTab(pageB, id);

  const snapshot = await filesOf(pageA);

  expect(snapshot.length).toBeGreaterThan(0);

  // From the tabs' side the server dies: every proxied socket drops at
  // once, while the worker restarts underneath on a new URL with fresh
  // storage — the test app recreates storage on reset, like a fleet
  // reschedule onto an empty disk. The tabs keep their origin and say so.
  dropProxyConnections();
  await app.reset();
  upstream = new URL(app.url.href);

  // The old sessions died with the old storage, so the tabs keep saying
  // the line they show on an opened tab while its socket is down.
  await pageA.waitForFunction(
    () => window.__studio.note() === "Reconnecting, your changes are kept",
    null,
    { timeout: 60_000 },
  );
  await pageA.screenshot({ path: "/tmp/live-reconnecting.png" });

  // Signing in again mints fresh sessions on the new worker; the old
  // project died with the old storage, so the same name seeds anew with
  // byte-identical files.
  await signIn(pageA);
  await signIn(pageB);

  const again = await provision(pageA, `${PROJECT}-kill`);
  expect(again).not.toBe(id);

  await openTab(pageA, again);
  await openTab(pageB, again);

  const afterA = await filesOf(pageA);
  const afterB = await filesOf(pageB);

  expect(fileTexts(afterA)).toEqual(fileTexts(snapshot));
  expect(afterB).toEqual(afterA);
}, 300_000);

test("undo per person and undo what the agent did", async () => {
  const token = await studioToken();
  const id = await provision(pageA, `${PROJECT}-undo`);

  await openTab(pageA, id);
  await openTab(pageB, id);

  const file = "pages/landing.tsx";

  await pageA.evaluate(() => {
    const studio = window.__studio;
    const filePath = "pages/landing.tsx";
    const before = String(studio.state().files.get(filePath));

    studio.text([
      { end: before.length, file: filePath, insert: "\n// person-undo\n", start: before.length },
    ]);
  });

  await pageB.waitForFunction(
    () => String(window.__studio.state().files.get("pages/landing.tsx")).includes("person-undo"),
    null,
    { timeout: 60_000 },
  );

  expect(await pageA.evaluate(() => window.__studio.undo())).toBe(true);

  await pageA.waitForFunction(
    () => !String(window.__studio.state().files.get("pages/landing.tsx")).includes("person-undo"),
    null,
    { timeout: 60_000 },
  );
  await pageB.waitForFunction(
    () => !String(window.__studio.state().files.get("pages/landing.tsx")).includes("person-undo"),
    null,
    { timeout: 60_000 },
  );

  await tool(id, token, "edit_artboard", {
    file,
    new: "// agent-undo-me\n",
    old: "",
  });

  await pageA.waitForFunction(
    () => String(window.__studio.state().files.get("pages/landing.tsx")).includes("agent-undo-me"),
    null,
    { timeout: 60_000 },
  );

  expect(await pageB.evaluate(() => window.__studio.undoAgent())).toBe(true);

  await pageA.waitForFunction(
    () => !String(window.__studio.state().files.get("pages/landing.tsx")).includes("agent-undo-me"),
    null,
    { timeout: 60_000 },
  );
  await pageB.waitForFunction(
    () => !String(window.__studio.state().files.get("pages/landing.tsx")).includes("agent-undo-me"),
    null,
    { timeout: 60_000 },
  );
}, 240_000);

test("an open text editor survives an agent edit of the same file", async () => {
  const token = await studioToken();
  const id = await provision(pageA, `${PROJECT}-overlay`);

  await openTab(pageA, id);
  await openTab(pageB, id);

  await pageA.evaluate(() => window.__studio.setZoom(1));
  await pageA.evaluate((artboard) => window.__studio.center(artboard), "landing");
  await pageA.evaluate((artboard) => window.__studio.select(artboard), "landing");
  await pageA.waitForFunction((artboard) => window.__studio.hosts.has(artboard), "landing", {
    timeout: 60_000,
  });

  const headline = pageA.frameLocator('[data-artboard="landing"] iframe[title]').locator("h1");
  await headline.waitFor({ timeout: 60_000 });

  const headlineBox = await headline.boundingBox();

  if (!headlineBox) {
    throw new Error("no headline box to double-click");
  }

  await pageA.mouse.dblclick(
    headlineBox.x + headlineBox.width / 2,
    headlineBox.y + headlineBox.height / 2,
  );
  await pageA.waitForSelector("[data-text-overlay]", { timeout: 30_000 });
  await pageA.screenshot({ path: "/tmp/live-overlay.png" });
  await pageA.keyboard.type("X");

  await tool(id, token, "edit_artboard", {
    file: "pages/landing.tsx",
    new: "// agent alongside\nexport default function Landing",
    old: "export default function Landing",
  });

  await pageA.waitForFunction(
    () =>
      String(window.__studio.state().files.get("pages/landing.tsx")).includes("agent alongside"),
    null,
    { timeout: 60_000 },
  );

  const overlay = await pageA.$("[data-text-overlay]");

  expect(overlay).not.toBeNull();

  const value = await pageA.evaluate(() => {
    // SAFETY: the overlay renders one input; absence reads as empty.
    const box = document.querySelector("[data-text-overlay]") as HTMLInputElement | null;

    return box?.value ?? "";
  });

  expect(value.includes("X")).toBe(true);

  await pageA.keyboard.press("Enter");

  await pageB.waitForFunction(
    () =>
      String(window.__studio.state().files.get("pages/landing.tsx")).includes("X") &&
      String(window.__studio.state().files.get("pages/landing.tsx")).includes("agent alongside"),
    null,
    { timeout: 60_000 },
  );
}, 240_000);

test("both tabs, the server and the exported files are identical", async () => {
  const token = await studioToken();
  const id = await provision(pageA, `${PROJECT}-final`);

  await openTab(pageA, id);
  await openTab(pageB, id);

  await tool(id, token, "edit_artboard", {
    file: "pages/landing.tsx",
    new: "Final fjords",
    old: "Shipping software across the fjords",
  });

  await pageA.waitForFunction(
    () => String(window.__studio.state().files.get("pages/landing.tsx")).includes("Final fjords"),
    null,
    { timeout: 60_000 },
  );
  await pageB.waitForFunction(
    () => String(window.__studio.state().files.get("pages/landing.tsx")).includes("Final fjords"),
    null,
    { timeout: 60_000 },
  );

  const filesA = await filesOf(pageA);
  const filesB = await filesOf(pageB);

  expect(filesB).toEqual(filesA);

  const manifestA = await pageA.evaluate(() => window.__studio.state().manifest);
  const manifestB = await pageB.evaluate(() => window.__studio.state().manifest);

  expect(manifestB).toEqual(manifestA);

  const seen = new Map<string, string>();

  for (const board of manifestA.artboards) {
    // eslint-disable-next-line no-await-in-loop -- reads walk every artboard once; order is irrelevant.
    const answer = await tool(id, token, "read_artboard", { artboard: board.id });

    // SAFETY: read_artboard answers project content carrying JSON.
    const parsed = JSON.parse(readProjectContent(answer)) as {
      file: string;
      shared: { file: string; source: string }[];
      source: string;
    };

    seen.set(parsed.file, parsed.source);

    for (const entry of parsed.shared) {
      seen.set(entry.file, entry.source);
    }
  }

  const tabFiles = new Map(fileTexts(filesA));

  for (const [file, source] of seen) {
    expect(source).toBe(tabFiles.get(file));
  }

  // The agent reads only what an artboard uses; a tab that starts from
  // nothing holds everything the server has.
  const fresh = await ctxB.newPage();
  await openTab(fresh, id);
  expect(await filesOf(fresh)).toEqual(filesA);
  await fresh.close();
  expect(problems).toEqual([]);
}, 240_000);

/** One simultaneous-open race: both tabs navigate before either syncs. */
const raceOnce = async (run: number): Promise<void> => {
  const id = await provision(pageA, `${PROJECT}-race-${String(run)}`);

  // Both tabs navigate before either syncs: the room seeds once, and the
  // tabs share it instead of each writing their own.
  await Promise.all([
    pageA.goto(`${base()}/p/${id}`, { waitUntil: "load" }),
    pageB.goto(`${base()}/p/${id}`, { waitUntil: "load" }),
  ]);

  await Promise.all([
    pageA.waitForSelector("[data-studio]"),
    pageB.waitForSelector("[data-studio]"),
  ]);

  await Promise.all([
    pageA.waitForFunction(() => window.__studio.state().manifest.artboards.length > 0, null, {
      timeout: 120_000,
    }),
    pageB.waitForFunction(() => window.__studio.state().manifest.artboards.length > 0, null, {
      timeout: 120_000,
    }),
  ]);

  // A duplicated seed would land twice the artboards and a later version;
  // one seed is 30 artboards at version 1 on both tabs.
  const [artboardsA, artboardsB] = await Promise.all([
    pageA.evaluate(() => window.__studio.state().manifest.artboards.length),
    pageB.evaluate(() => window.__studio.state().manifest.artboards.length),
  ]);

  expect(artboardsA).toBe(30);
  expect(artboardsB).toBe(30);

  const [versionA, versionB] = await Promise.all([
    pageA.evaluate(() => window.__studio.version()),
    pageB.evaluate(() => window.__studio.version()),
  ]);

  expect(versionA).toBe(1);
  expect(versionB).toBe(1);

  const [filesA, filesB] = await Promise.all([filesOf(pageA), filesOf(pageB)]);

  expect(fileTexts(filesB)).toEqual(fileTexts(filesA));
};

/** One screenshot call: what it says, and the pixel in the middle of each artboard asked for. */
const seenBy = async (page: Page, id: string, token: string, ids: readonly string[]) => {
  const response = await fetch(`${base()}/mcp`, {
    body: JSON.stringify({
      id: (rpcId += 1),
      jsonrpc: "2.0",
      method: "tools/call",
      params: { arguments: { project: id }, name: "screenshot" },
    }),
    headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
    method: "POST",
  });

  const { content } = decodeShot(await response.json()).result;

  expect(content.map((item) => item.type)).toEqual(["text", "image"]);

  const pixels = await page.evaluate(
    async ({ png, wanted }) => {
      const image = new Image();
      image.src = `data:image/png;base64,${png}`;
      await image.decode();
      const canvas = new OffscreenCanvas(image.naturalWidth, image.naturalHeight);
      const context = canvas.getContext("2d");
      context?.drawImage(image, 0, 0);
      const boards = window.__studio.state().manifest.artboards;
      const left = Math.min(...boards.map((board) => board.x));
      const top = Math.min(...boards.map((board) => board.y));
      const right = Math.max(...boards.map((board) => board.x + board.width));
      const scale = image.naturalWidth / (right - left);

      return wanted.map((name) => {
        const board = boards.find((entry) => entry.id === name);
        const x = ((board?.x ?? 0) + (board?.width ?? 0) / 2 - left) * scale;
        const y = ((board?.y ?? 0) + (board?.height ?? 0) / 2 - top) * scale;

        return [...(context?.getImageData(x, y, 1, 1).data ?? [])].slice(0, 3).join(" ");
      });
    },
    { png: content[1]?.data ?? "", wanted: ids },
  );

  return { pixels, text: content[0]?.text ?? "" };
};

test("an agent sees every artboard as it is now, or is told which it does not", async () => {
  const id = await provision(pageA, `${PROJECT}-shot`);
  const token = await studioToken();

  const add = async (name: string, body: string, x: number, size: number): Promise<void> => {
    await tool(id, token, "edit_artboard", {
      create: `export default function Board() {\n  return ${body};\n}\n`,
      file: `pages/${name}.tsx`,
    });
    await tool(id, token, "update_canvas", {
      ops: [
        { file: `pages/${name}.tsx`, height: size, id: name, op: "add", width: size, x, y: 9000 },
      ],
    });
  };

  // Noise hardly compresses: this canvas is over the size of one message
  // until the tab makes its picture smaller.
  await add(
    "noise",
    `<svg width="6000" height="6000"><filter id="n"><feTurbulence baseFrequency="0.02" numOctaves="4" /></filter><rect width="6000" height="6000" filter="url(#n)" /></svg>`,
    0,
    6000,
  );
  await add("picked", `<div style="height:1500px;background:#ff0000" />`, 6500, 1500);

  await openTab(pageA, id);
  await pageA.waitForFunction(() => window.__studio.shots().size >= 10, null, { timeout: 60_000 });

  // The selected artboard is a live frame and has no picture of its own,
  // and the new one is asked for before it ever was photographed.
  await pageA.evaluate(() => window.__studio.select("picked"));
  await add("late", `<div style="height:1500px;background:#00ff00" />`, 8500, 1500);

  const now = await seenBy(pageA, id, token, ["picked", "late"]);

  expect(now.pixels).toEqual(["255 0 0", "0 255 0"]);
  expect(now.text).not.toContain("out of date");

  // A tab in the background cannot photograph the change, and says so.
  await pageA.evaluate(() => {
    Object.defineProperty(document, "hidden", { configurable: true, get: () => true });
  });
  await tool(id, token, "edit_artboard", {
    file: "pages/late.tsx",
    new: "#0000ff",
    old: "#00ff00",
  });

  const hidden = await seenBy(pageA, id, token, []);

  expect(hidden.text).toContain("out of date");
  expect(hidden.text).toContain("late");
}, 240_000);

test("two tabs opening a fresh project at once see one version", async () => {
  for (let run = 0; run < 10; run += 1) {
    // eslint-disable-next-line no-await-in-loop -- the ten races run in order.
    await raceOnce(run);
  }
}, 600_000);

test("creating twice makes two projects; edits stay in the first", async () => {
  const token = await studioToken();
  const name = `${PROJECT}-reprovision`;
  const first = await provision(pageA, name);

  await openTab(pageA, first);

  const versionAfterSeed = await pageA.evaluate(() => window.__studio.version());
  expect(versionAfterSeed).toBe(1);

  const from = "Shipping software across the fjords";

  await tool(first, token, "edit_artboard", {
    file: "pages/landing.tsx",
    new: "Reprovisioned fjords",
    old: from,
  });

  await pageA.waitForFunction(
    () =>
      String(window.__studio.state().files.get("pages/landing.tsx")).includes(
        "Reprovisioned fjords",
      ),
    null,
    { timeout: 60_000 },
  );

  const versionAfterEdit = await pageA.evaluate(() => window.__studio.version());
  expect(versionAfterEdit).toBe(2);

  // The second create mints a new address instead of reusing one: its
  // seed stands alone at version 1, and the first project's edit is
  // untouched on every tab that opens it afterwards.
  const second = await provision(pageA, name);
  expect(second).not.toBe(first);

  await openTab(pageB, second);

  const kept = await pageB.evaluate(() =>
    String(window.__studio.state().files.get("pages/landing.tsx")).includes("Reprovisioned fjords"),
  );

  expect(kept).toBe(false);

  const versionAfterReprovision = await pageB.evaluate(() => window.__studio.version());
  expect(versionAfterReprovision).toBe(1);

  await openTab(pageA, first);

  const intact = await pageA.evaluate(() =>
    String(window.__studio.state().files.get("pages/landing.tsx")).includes("Reprovisioned fjords"),
  );

  expect(intact).toBe(true);
}, 240_000);
