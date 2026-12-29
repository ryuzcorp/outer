/**
 * Editing a live project while others change it: two tabs and an agent. The
 * person's gestures and typing go through the interface; the agent writes
 * above the element in the middle of them, or removes it.
 */

import { mkdir } from "node:fs/promises";
import path from "node:path";

import { readLayers } from "areia/source";
import type { Layer } from "areia/source";
import { chromium } from "playwright";
import type { Browser, Locator, Page, WebSocketRoute } from "playwright";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";
import { createTestApp } from "void/testing";

import { boardOf, click, onCanvas, outlined, zoomTo } from "./canvas-driver.ts";
import type { Target } from "./canvas-driver.ts";
import { startFakeOuter } from "./fake-outer.ts";
import type { FakeOuter } from "./fake-outer.ts";
import { SECRET, agentCall, provision, signIn } from "./live-app.ts";
import { buildApp } from "./serve.ts";

const root = path.join(import.meta.dirname, "..");
const SHOTS = process.env["STUDIO_SHOTS"];
const FILE = "pages/page.tsx";

let browser: Browser;
let outer: FakeOuter;
let app: Awaited<ReturnType<typeof createTestApp>>;
let base = "";
let project = "";
let pageA: Page;
let pageB: Page;
const problems: string[] = [];

beforeAll(async () => {
  outer = await startFakeOuter();
  await buildApp(root);
  app = await createTestApp({ root, vars: { OUTER_URL: outer.url, STUDIO_SECRET: SECRET } });
  // Artboard frames pool under *.localhost, so the tabs must use that name.
  base = `http://localhost:${app.url.port}`;
  browser = await chromium.launch({
    args: ["--enable-gpu", "--ignore-gpu-blocklist", "--use-angle=vulkan"],
    channel: "chromium",
  });

  const open = async (name: string): Promise<Page> => {
    const context = await browser.newContext({ viewport: { height: 900, width: 1600 } });
    const page = await context.newPage();
    page.on("pageerror", (error) => problems.push(`${name}: ${error.message}`));
    await signIn(base, page);

    return page;
  };

  pageA = await open("A");
  pageB = await open("B");
  project = await provision(base, pageA, `edit-live-${Date.now().toString(36)}`, "example");
}, 240_000);

afterAll(async () => {
  await browser?.close();
  await app?.[Symbol.asyncDispose]();
  await outer?.close();
});

const onPage = (page: Page): Target => ({ artboard: "page", file: FILE, page });

const source = (page: Page = pageA): Promise<string> =>
  page.evaluate((file) => String(window.__studio.state().files.get(file) ?? ""), FILE);

const children = async (page: Page = pageA): Promise<readonly Layer[]> =>
  readLayers(await source(page))[0]?.children ?? [];

/** What the page holds, in order, as the words on it. */
const words = async (page: Page = pageA): Promise<string> => {
  const layers = await children(page);

  return layers.map((layer) => layer.label).join(" | ");
};

const labelled = async (label: string, page: Page = pageA): Promise<Layer> => {
  const layers = await children(page);
  const found = layers.find((layer) => layer.label === label);

  if (!found) {
    throw new Error(`nothing on the page says ${label}`);
  }

  return found;
};

const open = async (page: Page): Promise<void> => {
  await page.goto(`${base}/p/${project}`, { waitUntil: "load" });
  await page.waitForFunction(() => window.__studio && window.__studio.hosts.size > 0, null, {
    timeout: 120_000,
  });
};

/** The agent writes a paragraph above the element that says `label`. */
const agentWritesAbove = async (label: string, note: string): Promise<void> => {
  const text = await source();
  const layer = await labelled(label);
  const element = text.slice(layer.start, layer.end);

  await agentCall(base, "edit", [project, FILE, element, `<p>${note}</p>\n      ${element}`]);
  await expect.poll(() => source(), { timeout: 30_000 }).toContain(note);
};

const insert = async (name: string, content: string): Promise<void> => {
  await pageA.getByRole("button", { exact: true, name: `Insert ${name}` }).click();
  const overlay = boardOf(onPage(pageA)).locator("[data-text-overlay]");
  await expect.poll(() => overlay.count(), { timeout: 60_000 }).toBe(1);
  await expect
    .poll(() => pageA.evaluate(() => document.activeElement?.matches("[data-text-overlay]")))
    .toBe(true);
  await pageA.keyboard.type(content);
  await pageA.keyboard.press("Enter");
  await expect.poll(() => source(), { timeout: 30_000 }).toContain(`>${content}<`);
  await outlined(onPage(pageA));
};

const shot = async (page: Page, name: string): Promise<void> => {
  if (SHOTS === undefined) {
    return;
  }

  await mkdir(SHOTS, { recursive: true });
  await page.screenshot({ animations: "disabled", path: path.join(SHOTS, `${name}.png`) });
};

test("one tab's new artboard and elements appear in the other", async () => {
  await open(pageA);
  await open(pageB);

  await pageA.getByRole("button", { name: "Artboard" }).click();
  await pageA.getByRole("menuitem", { name: /^Page/u }).click();
  await expect.poll(() => pageA.evaluate(() => window.__studio.selected().id)).toBe("page");
  await expect.poll(() => boardOf(onPage(pageA)).locator("iframe[title]").count()).toBe(1);
  await zoomTo(onPage(pageA), 0.6);

  await insert("heading", "Fjord news");
  await insert("button", "Buy ticket");

  // The other tab finds the new artboard at the end of its layers list.
  const row = pageB.locator('[data-layers] [role="treeitem"][data-row="page"]');
  await pageB.locator('[data-layers] [role="tree"]').hover();

  await expect
    .poll(async () => {
      await pageB.mouse.wheel(0, 2000);

      return row.count();
    })
    .toBe(1);
  await row.click();
  await expect.poll(() => words(pageB)).toBe("Page | Fjord news | Buy ticket");
  await expect.poll(() => boardOf(onPage(pageB)).locator("iframe[title]").count()).toBe(1);
  await zoomTo(onPage(pageB), 0.6);
}, 180_000);

test("a drag survives a paragraph the agent writes above it", async () => {
  await click(onPage(pageA), await labelled("Buy ticket"));
  const button = await onCanvas(onPage(pageA), await labelled("Buy ticket"));
  const heading = await onCanvas(onPage(pageA), await labelled("Fjord news"));

  await pageA.mouse.move(button.x + button.width / 2, button.y + button.height / 2);
  await pageA.mouse.down();
  await pageA.mouse.move(heading.x + 20, heading.y + 3, { steps: 10 });
  await expect.poll(() => boardOf(onPage(pageA)).locator("[data-drop-line]").count()).toBe(1);

  await agentWritesAbove("Fjord news", "Agent note");
  // Aim at the heading where it is now, and let go once the line is there.
  const moved = await onCanvas(onPage(pageA), await labelled("Fjord news"));
  await pageA.mouse.move(moved.x + 20, moved.y + 3);
  await expect
    .poll(async () => {
      const line = await boardOf(onPage(pageA)).locator("[data-drop-line]").boundingBox();

      return line ? Math.abs(line.y - moved.y) : Infinity;
    })
    .toBeLessThan(4);
  await shot(pageA, "live-drag");
  await pageA.mouse.up();

  await expect.poll(() => words()).toBe("Page | Agent note | Buy ticket | Fjord news");
  await expect.poll(() => words(pageB)).toBe("Page | Agent note | Buy ticket | Fjord news");
}, 180_000);

test("a resize lands on its element although the agent wrote above it", async () => {
  await click(onPage(pageA), await labelled("Buy ticket"));
  const before = await onCanvas(onPage(pageA), await labelled("Buy ticket"));
  const handle = await boardOf(onPage(pageA)).locator('[data-handle-edge="e"]').boundingBox();

  await pageA.mouse.move((handle?.x ?? 0) + 4, (handle?.y ?? 0) + 4);
  await pageA.mouse.down();
  await pageA.mouse.move((handle?.x ?? 0) + 124, (handle?.y ?? 0) + 4, { steps: 8 });
  await agentWritesAbove("Buy ticket", "Second note");
  await pageA.mouse.up();

  await expect.poll(() => source()).toMatch(/width: \d+/u);
  await expect
    .poll(async () => {
      const after = await onCanvas(onPage(pageA), await labelled("Buy ticket"));

      return after.width - before.width;
    })
    .toBeGreaterThan(80);

  const note = await onCanvas(onPage(pageA), await labelled("Second note"));
  const title = await onCanvas(onPage(pageA), await labelled("Page"));
  expect(note.width).toBeCloseTo(title.width, 0);
}, 180_000);

test("a drag of an element the agent removed writes nothing", async () => {
  await click(onPage(pageA), await labelled("Buy ticket"));
  const button = await onCanvas(onPage(pageA), await labelled("Buy ticket"));
  const title = await onCanvas(onPage(pageA), await labelled("Page"));

  await pageA.mouse.move(button.x + button.width / 2, button.y + button.height / 2);
  await pageA.mouse.down();
  await pageA.mouse.move(title.x + 20, title.y + 3, { steps: 10 });

  const layer = await labelled("Buy ticket");
  const text = await source();
  await agentCall(base, "edit", [project, FILE, text.slice(layer.start, layer.end), ""]);
  await expect.poll(() => source()).not.toContain("Buy ticket");
  const removed = await source();

  await pageA.mouse.up();
  // The next version anyone sees is still the agent's.
  await expect.poll(() => source(pageB)).toBe(removed);
  expect(await source()).toBe(removed);
  expect(await pageA.evaluate(() => window.__studio.selected().element)).toBeNull();
}, 180_000);

test("words typed into a field go to their element after a remote insert", async () => {
  await click(onPage(pageB), await labelled("Fjord news", pageB));
  const field = pageB.locator("[data-panel] textarea").first();
  await field.fill("Harbour news");

  await agentWritesAbove("Fjord news", "Third note");
  await field.press("Tab");

  await expect.poll(() => words(pageB)).toContain("Third note | Harbour news");
  await expect.poll(() => words()).toContain("Third note | Harbour news");
  await shot(pageB, "live-two-tabs");
}, 180_000);

test("the canvas drop line follows when the agent writes during a drag", async () => {
  const before = await children();
  const [first] = before;
  const last = before.at(-1);

  if (!first || !last) {
    throw new Error("the page is empty");
  }

  await click(onPage(pageA), first);
  const from = await onCanvas(onPage(pageA), first);
  const end = await onCanvas(onPage(pageA), last);
  const line = boardOf(onPage(pageA)).locator("[data-drop-line]");

  /** How far the line is below the bottom of the last element. */
  const gap = async (): Promise<number> => {
    const element = await onCanvas(onPage(pageA), await labelled(last.label));
    const box = await line.boundingBox();

    return box ? Math.abs(box.y - element.y - element.height) : Infinity;
  };

  await pageA.mouse.move(from.x + from.width / 2, from.y + from.height / 2);
  await pageA.mouse.down();
  // Far below everything: the drop is after the last element, wherever that is.
  await pageA.mouse.move(end.x + 20, end.y + end.height + 150, { steps: 10 });
  await expect.poll(gap).toBeLessThan(2);
  const drawn = await line.boundingBox();

  await agentWritesAbove(first.label, "Top note");
  // The pointer has not moved since.
  await expect.poll(gap, { timeout: 30_000 }).toBeLessThan(2);
  const followed = await line.boundingBox();
  expect(followed?.y).toBeGreaterThan((drawn?.y ?? 0) + 5);
  await shot(pageA, "live-drag-follows");

  const written = await source();
  await pageA.keyboard.press("Escape");
  await pageA.mouse.up();
  expect(await source()).toBe(written);
}, 180_000);

test("the layers drop line follows when the agent writes during a drag", async () => {
  const before = await children();
  const [moving, below] = before.slice(-2);

  if (!moving || !below) {
    throw new Error("the page holds fewer than two elements");
  }

  await click(onPage(pageA), moving);
  const layers = pageA.locator("[data-layers]");
  const item = (label: string) => layers.getByRole("treeitem").filter({ hasText: label });
  // The page is the last artboard: the end of the list holds its rows.
  await layers.getByRole("tree").hover();
  await pageA.mouse.wheel(0, 4000);
  await expect
    .poll(async () => {
      const last = await item(below.label).boundingBox();

      return last?.y ?? Infinity;
    })
    .toBeLessThan(900 - 27);
  const from = await item(moving.label).boundingBox();
  const to = await item(below.label).boundingBox();

  await pageA.mouse.move((from?.x ?? 0) + 60, (from?.y ?? 0) + 14);
  await pageA.mouse.down();
  await pageA.mouse.move((to?.x ?? 0) + 60, (to?.y ?? 0) + (to?.height ?? 0) - 4, { steps: 8 });
  await expect.poll(() => layers.locator("[data-drop-line]").count()).toBe(1);

  // Everything steps down a row, so the dragged one now rests under the pointer.
  await agentWritesAbove(moving.label, "Row note");
  await expect.poll(() => layers.locator("[data-drop-line]").count()).toBe(0);
  await shot(pageA, "live-layers-follows");

  const written = await source();
  await pageA.mouse.up();
  expect(await source()).toBe(written);
}, 180_000);

test("leaving an untouched canvas text draft writes nothing; a touched one wins and undoes to remote", async () => {
  await click(onPage(pageA), await labelled("Harbour news"));
  const box = await onCanvas(onPage(pageA), await labelled("Harbour news"));
  await pageA.mouse.dblclick(box.x + box.width / 2, box.y + box.height / 2);

  const overlay = boardOf(onPage(pageA)).locator("[data-text-overlay]");
  await expect.poll(() => overlay.count(), { timeout: 30_000 }).toBe(1);

  // Remote changes the text while the overlay is open and untouched.
  await agentCall(base, "edit", [project, FILE, "Harbour news", "Remote headline"]);
  await expect.poll(() => source(), { timeout: 30_000 }).toContain("Remote headline");

  // Click elsewhere on the header without typing: nothing is written back.
  await pageA.locator("h1").first().click();
  await expect.poll(() => overlay.count()).toBe(0);
  await expect.poll(() => source(pageA)).toContain("Remote headline");
  await expect.poll(() => source(pageB)).toContain("Remote headline");

  // Reopen untouched and close with Enter: still writes nothing.
  const box2 = await onCanvas(onPage(pageA), await labelled("Remote headline"));
  await pageA.mouse.dblclick(box2.x + box2.width / 2, box2.y + box2.height / 2);
  await expect.poll(() => overlay.count(), { timeout: 30_000 }).toBe(1);
  await agentCall(base, "edit", [project, FILE, "Remote headline", "Second remote"]);
  await expect.poll(() => source(), { timeout: 30_000 }).toContain("Second remote");
  await pageA.keyboard.press("Enter");
  await expect.poll(() => overlay.count()).toBe(0);
  await expect.poll(() => source(pageA)).toContain("Second remote");
  await expect.poll(() => source(pageB)).toContain("Second remote");

  // Now type into the overlay while remote also edits it: person wins, undo brings remote back.
  const box3 = await onCanvas(onPage(pageA), await labelled("Second remote"));
  await pageA.mouse.dblclick(box3.x + box3.width / 2, box3.y + box3.height / 2);
  await expect.poll(() => overlay.count(), { timeout: 30_000 }).toBe(1);
  await pageA.keyboard.type("Person version");
  await agentCall(base, "edit", [project, FILE, "Second remote", "Agent version"]);
  await expect.poll(() => source(), { timeout: 30_000 }).toContain("Agent version");
  await pageA.keyboard.press("Enter");
  await expect.poll(() => overlay.count()).toBe(0);
  await expect.poll(() => source(pageA)).toContain("Person version");
  await expect.poll(() => source(pageB)).toContain("Person version");

  await pageA.keyboard.press("Control+z");
  await expect.poll(() => source(pageA)).toContain("Agent version");
  await expect.poll(() => source(pageB)).toContain("Agent version");
}, 180_000);

test("deleting an element while typing closes the overlay at once and offers the text to copy", async () => {
  const box = await onCanvas(onPage(pageA), await labelled("Agent version"));
  await pageA.mouse.dblclick(box.x + box.width / 2, box.y + box.height / 2);

  const overlay = boardOf(onPage(pageA)).locator("[data-text-overlay]");
  await expect.poll(() => overlay.count(), { timeout: 30_000 }).toBe(1);
  await pageA.keyboard.type("Unsaved draft words");

  const layer = await labelled("Agent version");
  const text = await source();
  await agentCall(base, "edit", [project, FILE, text.slice(layer.start, layer.end), ""]);

  // Overlay and selection chrome close at once without clicking away.
  await expect.poll(() => overlay.count(), { timeout: 30_000 }).toBe(0);
  await expect.poll(() => boardOf(onPage(pageA)).locator("[data-selection]").count()).toBe(0);
  await expect.poll(() => boardOf(onPage(pageA)).locator("[data-handle-edge]").count()).toBe(0);

  const notice = pageA.locator("[data-lost-text]");
  await expect.poll(() => notice.count()).toBe(1);
  const body = (await notice.textContent()) ?? "";
  expect(body).toContain("deleted");
  expect(body).toContain("Unsaved draft words");

  await notice.getByRole("button", { name: "Copy text" }).click();
  await expect.poll(() => notice.textContent()).toContain("Copied");
  await notice.getByRole("button", { name: "Dismiss" }).click();
  await expect.poll(() => notice.count()).toBe(0);
}, 180_000);

test("words added to a text keep what someone else changed elsewhere in it", async () => {
  const box = await onCanvas(onPage(pageA), await labelled("Third note"));
  await click(onPage(pageA), await labelled("Third note"));
  await pageA.mouse.dblclick(box.x + box.width / 2, box.y + box.height / 2);

  const overlay = boardOf(onPage(pageA)).locator("[data-text-overlay]");
  await expect.poll(() => overlay.count(), { timeout: 30_000 }).toBe(1);
  await pageA.keyboard.press("End");
  await pageA.keyboard.type(" today");
  await agentCall(base, "edit", [project, FILE, ">Third note<", ">Fourth note<"]);
  await expect.poll(() => source(), { timeout: 30_000 }).toContain(">Fourth note<");
  await pageA.keyboard.press("Enter");

  await expect.poll(() => source(pageA)).toContain(">Fourth note today<");
  await expect.poll(() => source(pageB)).toContain(">Fourth note today<");
}, 180_000);

test("words in the panel's Text field are offered to copy when their element is deleted", async () => {
  await click(onPage(pageA), await labelled("Fourth note today"));
  const field = pageA.locator('[data-panel] textarea[name="text"]');
  await field.fill("Panel words");

  const layer = await labelled("Fourth note today");
  const text = await source();
  await agentCall(base, "edit", [project, FILE, text.slice(layer.start, layer.end), ""]);

  const notice = pageA.locator("[data-lost-text]");
  await expect.poll(() => notice.textContent(), { timeout: 30_000 }).toContain("Panel words");
  expect(await source()).not.toContain("Panel words");
}, 180_000);

test("undo leaves what someone else changed since and says so", async () => {
  await insert("heading", "Tide table");
  await agentCall(base, "edit", [project, FILE, ">Tide table<", ">Ferry table<"]);
  await expect.poll(() => source(), { timeout: 30_000 }).toContain(">Ferry table<");

  await pageA.keyboard.press("Control+z");

  await expect
    .poll(() => pageA.getByRole("status").allTextContents())
    .toContain("Someone changed this since, so undo left it.");
  expect(await source()).toContain(">Ferry table<");
  await expect.poll(() => source(pageB)).toContain(">Ferry table<");
}, 180_000);

test("words left out because the agent changed the text first are offered to copy", async () => {
  // Hold back what the room tells this tab, so it types over text already changed.
  let held: (Buffer | string)[] | null = null;
  const sockets: WebSocketRoute[] = [];

  await pageA.routeWebSocket(/\/studio\/live\//u, (socket) => {
    const room = socket.connectToServer();
    sockets.push(socket);

    room.onMessage((message) => {
      if (held === null) {
        socket.send(message);
      } else {
        held.push(message);
      }
    });
  });

  await open(pageA);
  await zoomTo(onPage(pageA), 0.6);
  const layer = await labelled("Ferry table");
  await click(onPage(pageA), layer);
  const box = await onCanvas(onPage(pageA), layer);
  await pageA.mouse.dblclick(box.x + box.width / 2, box.y + box.height / 2);

  const overlay = boardOf(onPage(pageA)).locator("[data-text-overlay]");
  await expect.poll(() => overlay.count(), { timeout: 30_000 }).toBe(1);
  await pageA.keyboard.type("Sailing times");

  held = [];
  await agentCall(base, "edit", [project, FILE, ">Ferry table<", ">Agent table<"]);
  await pageA.keyboard.press("Enter");
  await expect.poll(() => source(pageA)).toContain(">Sailing times<");

  for (const message of held) {
    sockets.at(-1)?.send(message);
  }

  held = null;

  const notice = pageA.locator("[data-lost-text]");
  await expect.poll(() => notice.textContent(), { timeout: 30_000 }).toContain("Sailing times");
  expect(await notice.textContent()).toContain("your change was left out");
  // Said once, beside the words, and not again in the header.
  expect(await pageA.getByText("your change was left out").count()).toBe(1);
  await expect.poll(() => source(pageA)).toContain(">Agent table<");
  await expect.poll(() => source(pageB)).toContain(">Agent table<");
  expect(await source(pageA)).not.toContain("Sailing times");
  await shot(pageA, "live-left-out");
}, 180_000);

const LANDING = "pages/landing.tsx";

/** Both tabs on a new project of their own, its landing page open. */
const freshLanding = async (name: string): Promise<void> => {
  project = await provision(base, pageA, `${name}-${Date.now().toString(36)}`, "example");

  await open(pageA);
  await open(pageB);
  await expect.poll(() => elementRow(pageA, "h1").count(), { timeout: 60_000 }).toBe(1);
  await expect.poll(() => elementRow(pageB, "h1").count(), { timeout: 60_000 }).toBe(1);
};

const landing = (page: Page): Promise<string> =>
  page.evaluate((file) => String(window.__studio.state().files.get(file) ?? ""), LANDING);

const elementRow = (page: Page, tag: string): Locator =>
  page.locator(`[data-layers] [role="treeitem"][data-row="${tag}"]`).first();

/** The tag of the row the tree names, or the role with DOM focus. */
const activeRow = (page: Page): Promise<string | null> =>
  page.evaluate(() => {
    const id = document
      .querySelector('[data-layers] [role="tree"]')
      ?.getAttribute("aria-activedescendant");

    const row =
      id === null || id === undefined || id === ""
        ? null
        : document.querySelector(`#${CSS.escape(id)}`);

    if (row instanceof HTMLElement) {
      return row.dataset["row"] ?? null;
    }

    return document.activeElement?.getAttribute("role") ?? null;
  });

const hasLanding = (page: Page): Promise<boolean> =>
  page.evaluate(() =>
    window.__studio.state().manifest.artboards.some((board) => board.id === "landing"),
  );

const refused = async (page: Page): Promise<void> => {
  await expect
    .poll(() => page.locator("header").textContent())
    .toContain("Select something to delete.");
  expect(await hasLanding(page)).toBe(true);
};

const HEADING = "Shipping software across the fjords";
const LEAD = "Northwind is the quiet backbone";

test("the layers focus stays on its element, and Delete after another tab removed it does nothing", async () => {
  await freshLanding("delete-row");
  await elementRow(pageB, "h1").click();

  await elementRow(pageA, "Nav").click();
  await pageA.keyboard.press("Alt+ArrowDown");
  await expect
    .poll(async () => {
      const code = await landing(pageB);

      return code.indexOf("<Nav />") - code.indexOf(HEADING);
    })
    .toBeGreaterThan(0);
  expect(await activeRow(pageA)).toBe("Nav");
  await expect.poll(() => activeRow(pageB)).toBe("h1");

  await elementRow(pageA, "h1").click();
  await pageA.keyboard.press("Delete");
  await expect.poll(() => landing(pageB)).not.toContain(HEADING);
  await expect.poll(() => activeRow(pageB)).toBe("tree");

  await pageB.keyboard.press("Delete");
  await refused(pageB);
  expect(await landing(pageB)).toContain(LEAD);
}, 180_000);

test("Delete after another tab removed the selected element never takes the artboard", async () => {
  await freshLanding("delete-canvas");
  const target: Target = { artboard: "landing", file: LANDING, page: pageB };
  const heading = readLayers(await landing(pageB))[0]?.children[1]?.children[1];
  await click(target, heading);

  await elementRow(pageA, "h1").click();
  await pageA.keyboard.press("Delete");
  await expect.poll(() => landing(pageB)).not.toContain(HEADING);

  await pageB.keyboard.press("Delete");
  await refused(pageB);
  await pageB.keyboard.press("Delete");
  expect(await hasLanding(pageB)).toBe(true);

  // Its title chooses the artboard itself.
  await zoomTo(target, 0.5);
  await boardOf(target).locator("[data-handle]").click();
  await pageB.keyboard.press("Delete");
  await expect.poll(() => hasLanding(pageA)).toBe(false);
}, 180_000);

test("a remote edit above keeps the typed style and the element", async () => {
  await freshLanding("style-remote");
  const target: Target = { artboard: "landing", file: LANDING, page: pageA };
  const heading = readLayers(await landing(pageA))[0]?.children[1]?.children[1];
  await click(target, heading);

  const color = pageA.locator('[data-panel] input[name="color"]').first();
  await color.focus();
  await pageA.keyboard.type("#ff00");

  // The other tab adds a paragraph above the heading.
  const text = await landing(pageB);
  const layer = readLayers(text)[0]?.children[1]?.children[1];
  const element = text.slice(layer?.start ?? 0, layer?.end ?? 0);
  await agentCall(base, "edit", [
    project,
    LANDING,
    element,
    `<p>Agent paragraph</p>\n      ${element}`,
  ]);
  await expect.poll(() => landing(pageA)).toContain("Agent paragraph");

  // The field kept the typed text and the focus.
  await expect
    .poll(() => pageA.evaluate(() => document.activeElement?.getAttribute("name")))
    .toBe("color");
  const typed = await color.inputValue();
  expect(typed.endsWith("#ff00")).toBe(true);

  // Backspace edits the field, not the element.
  await pageA.keyboard.press("Backspace");
  expect(await color.inputValue()).toBe(typed.slice(0, -1));
  expect(await landing(pageA)).toContain(HEADING);
}, 180_000);

test("neither tab threw", () => {
  expect(problems).toEqual([]);
});
