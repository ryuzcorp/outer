import { writeFileSync } from "node:fs";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

import type { JsonValue } from "areia/live";
import type { FileContent } from "areia/project";
import { Schema } from "effect";
import { chromium } from "playwright";
import type { Browser, BrowserContext, Page } from "playwright";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";

import { readProjectContent } from "../server/live/mcp.ts";
import { buildAndServe, serve } from "./serve.ts";
import type { Served } from "./serve.ts";
import "./studio-probe.ts";

/**
 * Two tabs and one MCP agent against a built worker with a live project:
 * person edits, drags, agent edits, an agent-added artboard, a kill and
 * restart in between, a broken file and its repair, undo per person and
 * undo-the-agent, presence, the reconnecting line and an open text editor
 * that survives an agent edit of the same file. At the end both tabs, the
 * server and the exported files are identical.
 *
 * Runs against `vp preview` of a token-baked build (the setup token never
 * ships: production builds 404 both routes). Ports: live 5258.
 */

const root = path.join(import.meta.dirname, "..");
const PORT = 5258;
const SETUP = "live-test-setup-token";

// Unique per suite run: preview storage persists across restarts, so fixed
// names would reopen the previous run's edited documents.
const RUN = Date.now().toString(36);
const PROJECT = `studio-live-${RUN}`;
const LATENCY_EDITS = 30;

let browser: Browser;
let app: Served;
let ctxA: BrowserContext;
let ctxB: BrowserContext;
let pageA: Page;
let pageB: Page;
const problems: string[] = [];

const base = (): string => app.url;

beforeAll(async () => {
  app = await buildAndServe(root, PORT, { VITE_STUDIO_SETUP_TOKEN: SETUP });
  browser = await chromium.launch();
  ctxA = await browser.newContext({ viewport: { height: 1080, width: 1920 } });
  ctxB = await browser.newContext({ viewport: { height: 1080, width: 1920 } });
  pageA = await ctxA.newPage();
  pageB = await ctxB.newPage();
  pageA.on("pageerror", (error) => problems.push(`A: ${error.message}`));
  pageB.on("pageerror", (error) => problems.push(`B: ${error.message}`));
}, 240_000);

afterAll(async () => {
  await browser?.close();
  app?.stop();
});

const Provisioned = Schema.Struct({
  name: Schema.String,
  token: Schema.String,
});

const decodeProvisioned = Schema.decodeUnknownSync(Provisioned);

const provision = async (name: string): Promise<string> => {
  const response = await fetch(`${base()}/studio/projects`, {
    body: JSON.stringify({ name }),
    headers: { "content-type": "application/json", "x-setup-token": SETUP },
    method: "POST",
  });

  expect(response.status).toBe(200);

  return decodeProvisioned(await response.json()).token;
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

const rpc = async (
  project: string,
  token: string,
  method: string,
  params: JsonValue,
): Promise<{ error: boolean; text: string }> => {
  const response = await fetch(`${base()}/studio/mcp/${project}`, {
    body: JSON.stringify({ id: (rpcId += 1), jsonrpc: "2.0", method, params }),
    headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
    method: "POST",
  });

  const decoded = decodeMcp(await response.json());
  const [first] = decoded.result.content;

  return { error: decoded.result.isError ?? false, text: first?.text ?? "" };
};

const tool = async (
  project: string,
  token: string,
  name: string,
  toolArgs: JsonValue,
): Promise<string> => {
  const answer = await rpc(project, token, "tools/call", { arguments: toolArgs, name });

  expect(answer.error).toBe(false);

  return answer.text;
};

const openTab = async (page: Page, project: string, token: string): Promise<void> => {
  await page.goto(`${base()}/p/${project}#key=${token}`, { waitUntil: "load" });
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
  const token = await provision(PROJECT);

  await openTab(pageA, PROJECT, token);
  await openTab(pageB, PROJECT, token);

  const manifestA = await pageA.evaluate(() => window.__studio.state().manifest.artboards.length);
  const manifestB = await pageB.evaluate(() => window.__studio.state().manifest.artboards.length);

  expect(manifestA).toBeGreaterThan(0);
  expect(manifestB).toBe(manifestA);

  await pageA.evaluate((id) => window.__studio.select(id), "pricing");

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

  await pageB.screenshot({ path: "/tmp/live-presence.png" });
}, 240_000);

test("every guest on one artboard stays readable, never your own", async () => {
  const token = await provision(`${PROJECT}-guests`);

  await openTab(pageA, `${PROJECT}-guests`, token);
  await openTab(pageB, `${PROJECT}-guests`, token);

  await pageA.evaluate((id) => window.__studio.select(id), "landing");
  await pageB.evaluate((id) => window.__studio.select(id), "landing");

  // The agent touches the landing file, so its presence joins the board.
  // The next selection announcement carries the fresh list to both tabs.
  await tool(`${PROJECT}-guests`, token, "edit_artboard", {
    file: "pages/landing.tsx",
    new: "Shipping software across the outer fjords",
    old: "Shipping software across the fjords",
  });
  await pageA.evaluate((id) => window.__studio.select(id), "landing");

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
  const token = await provision(`${PROJECT}-move`);

  await openTab(pageA, `${PROJECT}-move`, token);
  await openTab(pageB, `${PROJECT}-move`, token);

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
  const token = await provision(`${PROJECT}-latency`);

  await openTab(pageA, `${PROJECT}-latency`, token);
  await openTab(pageB, `${PROJECT}-latency`, token);

  const file = "pages/landing.tsx";

  const source = await pageA.evaluate(
    (filePath) => String(window.__studio.state().files.get(filePath)),
    file,
  );

  const from = "Shipping software across the fjords";

  expect(source.includes(from)).toBe(true);

  await tool(`${PROJECT}-latency`, token, "edit_artboard", {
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
    await tool(`${PROJECT}-latency`, token, "edit_artboard", { file, new: next, old: want });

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
  const token = await provision(`${PROJECT}-board`);

  await openTab(pageA, `${PROJECT}-board`, token);
  await openTab(pageB, `${PROJECT}-board`, token);

  await tool(`${PROJECT}-board`, token, "edit_artboard", {
    create: "export default function Agent() {\n  return <main><h1>Agent board</h1></main>;\n}",
    file: "pages/agent.tsx",
  });

  await tool(`${PROJECT}-board`, token, "update_canvas", {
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
  const token = await provision(`${PROJECT}-broken`);

  await openTab(pageA, `${PROJECT}-broken`, token);
  await openTab(pageB, `${PROJECT}-broken`, token);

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

  await tool(`${PROJECT}-broken`, token, "edit_artboard", {
    file: "pages/landing.tsx",
    new: "export default function Landing() {\n  return <main><h1>Repaired fjords</h1></main>;\n}",
    old: "export default (",
  });

  await pageA.waitForFunction(() => window.__studio.note() === "", null, { timeout: 60_000 });
  await awaitFrameText(pageA, "landing", "Repaired fjords");
  await awaitFrameText(pageB, "landing", "Repaired fjords");
}, 240_000);

test("the server dies and comes back; tabs, server and files agree", async () => {
  const token = await provision(`${PROJECT}-kill`);

  await openTab(pageA, `${PROJECT}-kill`, token);
  await openTab(pageB, `${PROJECT}-kill`, token);

  const snapshot = await filesOf(pageA);

  expect(snapshot.length).toBeGreaterThan(0);

  // The tabs must ride out a crash, not a graceful shutdown.
  app.kill();

  // The connection line while the socket is down.
  await pageA.waitForFunction(
    () => window.__studio.note() === "Reconnecting, your changes are kept",
    null,
    { timeout: 60_000 },
  );
  await pageA.screenshot({ path: "/tmp/live-reconnecting.png" });

  app = await serve(root, PORT);

  await pageA.waitForFunction(() => window.__studio.note() === "", null, { timeout: 120_000 });
  await pageB.waitForFunction(() => window.__studio.note() === "", null, { timeout: 120_000 });

  const afterA = await filesOf(pageA);
  const afterB = await filesOf(pageB);

  expect(afterA).toEqual(snapshot);
  expect(afterB).toEqual(snapshot);
}, 300_000);

test("undo per person and undo what the agent did", async () => {
  const token = await provision(`${PROJECT}-undo`);

  await openTab(pageA, `${PROJECT}-undo`, token);
  await openTab(pageB, `${PROJECT}-undo`, token);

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

  await tool(`${PROJECT}-undo`, token, "edit_artboard", {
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
  const token = await provision(`${PROJECT}-overlay`);

  await openTab(pageA, `${PROJECT}-overlay`, token);
  await openTab(pageB, `${PROJECT}-overlay`, token);

  await pageA.evaluate(() => window.__studio.setZoom(1));
  await pageA.evaluate((id) => window.__studio.center(id), "landing");
  await pageA.evaluate((id) => window.__studio.select(id), "landing");
  await pageA.waitForFunction((id) => window.__studio.hosts.has(id), "landing", {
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

  await tool(`${PROJECT}-overlay`, token, "edit_artboard", {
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
  const token = await provision(`${PROJECT}-final`);

  await openTab(pageA, `${PROJECT}-final`, token);
  await openTab(pageB, `${PROJECT}-final`, token);

  await tool(`${PROJECT}-final`, token, "edit_artboard", {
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
    const answer = await rpc(`${PROJECT}-final`, token, "tools/call", {
      arguments: { artboard: board.id },
      name: "read_artboard",
    });

    expect(answer.error).toBe(false);

    // SAFETY: read_artboard answers project content carrying JSON.
    const parsed = JSON.parse(readProjectContent(answer.text)) as {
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
  await openTab(fresh, `${PROJECT}-final`, token);
  expect(await filesOf(fresh)).toEqual(filesA);
  await fresh.close();
  expect(problems).toEqual([]);
}, 240_000);

/** One simultaneous-open race: both tabs navigate before either syncs. */
const raceOnce = async (run: number): Promise<void> => {
  const name = `${PROJECT}-race-${String(run)}`;
  const token = await provision(name);

  // Both tabs navigate before either syncs: the room seeds once, and the
  // tabs share it instead of each writing their own.
  await Promise.all([
    pageA.goto(`${base()}/p/${name}#key=${token}`, { waitUntil: "load" }),
    pageB.goto(`${base()}/p/${name}#key=${token}`, { waitUntil: "load" }),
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

test("two tabs opening a fresh project at once see one version", async () => {
  for (let run = 0; run < 10; run += 1) {
    // eslint-disable-next-line no-await-in-loop -- the ten races run in order.
    await raceOnce(run);
  }
}, 600_000);

test("provisioning twice keeps every edit", async () => {
  const name = `${PROJECT}-reprovision`;
  const first = await provision(name);

  await openTab(pageA, name, first);

  const versionAfterSeed = await pageA.evaluate(() => window.__studio.version());
  expect(versionAfterSeed).toBe(1);

  const from = "Shipping software across the fjords";

  await tool(name, first, "edit_artboard", {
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

  // The second provision changes nothing: same token, same version, the
  // edit intact, on every tab that opens afterwards.
  const second = await provision(name);
  expect(second).toBe(first);

  await openTab(pageB, name, second);

  const kept = await pageB.evaluate(() =>
    String(window.__studio.state().files.get("pages/landing.tsx")).includes("Reprovisioned fjords"),
  );

  expect(kept).toBe(true);

  const versionAfterReprovision = await pageB.evaluate(() => window.__studio.version());
  expect(versionAfterReprovision).toBe(2);
}, 240_000);
