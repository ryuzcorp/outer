import { mkdir } from "node:fs/promises";
import path from "node:path";

import { readLayers } from "areia/source";
import type { Layer } from "areia/source";
import { chromium } from "playwright";
import type { Browser, Locator, Page } from "playwright";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";

import { buildAndServe } from "./serve.ts";
import type { Served } from "./serve.ts";
import "./studio-probe.ts";

/**
 * Builds a small page from a new artboard with the mouse and keyboard:
 * insert, type, reorder in the layers list and on the canvas, resize, style,
 * copy, duplicate, delete, and undo back to the exact bytes it started from.
 * The probe only reads; every change goes through the interface.
 */

const root = path.join(import.meta.dirname, "..");
const SHOTS = process.env["STUDIO_SHOTS"];
const FILE = "pages/page.tsx";
let browser: Browser;
let page: Page;
let app: Served;
const problems: string[] = [];

beforeAll(async () => {
  app = await buildAndServe(root, 5258);
  browser = await chromium.launch({
    args: ["--enable-gpu", "--ignore-gpu-blocklist", "--use-angle=vulkan"],
    channel: "chromium",
  });
  page = await browser.newPage({ viewport: { height: 900, width: 1600 } });
  page.on("pageerror", (error) => problems.push(error.message));
}, 240_000);

afterAll(async () => {
  await browser?.close();
  app?.stop();
});

const source = (): Promise<string> =>
  page.evaluate((file) => String(window.__studio.state().files.get(file) ?? ""), FILE);

/** Every file and the canvas, as one comparable string. */
const project = (): Promise<string> =>
  page.evaluate(() => {
    const { files, manifest } = window.__studio.state();

    return JSON.stringify({
      files: [...files].toSorted(([a], [b]) => a.localeCompare(b)),
      manifest,
    });
  });

/** The element tree as one line: `div(h1 p)`. */
const outlineOf = (layers: readonly Layer[]): string =>
  layers
    .map((layer) =>
      layer.children.length === 0 ? layer.tag : `${layer.tag}(${outlineOf(layer.children)})`,
    )
    .join(" ");

/** The page's children, as the layers list orders them. */
const body = async (): Promise<readonly Layer[]> => readLayers(await source())[0]?.children ?? [];

const board = (): Locator => page.locator('[data-artboard="page"]');

/** An element of the page, on screen, once the frame shows the current build. */
const onCanvas = async (layer: Layer | undefined) => {
  if (!layer) {
    throw new Error("no such element");
  }

  const frame = board().locator("iframe[title]");

  const element = page
    .frameLocator('[data-artboard="page"] iframe[title]')
    .locator(`[data-areia-source="${FILE}:${String(layer.start)}"]`);

  await expect.poll(() => element.count(), { timeout: 60_000 }).toBe(1);
  // Playwright ignores the canvas's scale inside a frame, so it is applied here.
  const outer = await frame.boundingBox();

  const inner = await element.evaluate((node) => ({
    ...node.getBoundingClientRect().toJSON(),
    full: window.innerWidth,
  }));

  if (!outer) {
    throw new Error("the frame has no box");
  }

  const scale = outer.width / inner.full;

  return {
    height: inner.height * scale,
    width: inner.width * scale,
    x: outer.x + inner.x * scale,
    y: outer.y + inner.y * scale,
  };
};

const selected = async (): Promise<void> => {
  await expect.poll(() => board().locator("[data-selection]").count(), { timeout: 60_000 }).toBe(1);
};

const click = async (layer: Layer | undefined): Promise<void> => {
  const box = await onCanvas(layer);
  await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
  await expect
    .poll(() => page.evaluate(() => window.__studio.selected().element?.source.start), {
      timeout: 30_000,
    })
    .toBe(layer?.start);
  await selected();
};

/** A new text element opens its editor: replace the words and confirm. */
const type = async (words: string): Promise<void> => {
  const overlay = board().locator("[data-text-overlay]");
  await expect.poll(() => overlay.count(), { timeout: 60_000 }).toBe(1);
  await expect
    .poll(() => page.evaluate(() => document.activeElement?.matches("[data-text-overlay]")))
    .toBe(true);
  await page.keyboard.type(words);
  await page.keyboard.press("Enter");
  await expect.poll(source, { timeout: 30_000 }).toContain(`>${words}<`);
  await selected();
};

const insert = (name: string): Promise<void> =>
  page.getByRole("button", { exact: true, name: `Insert ${name}` }).click();

const row = (tag: string, nth = 0): Locator =>
  page.locator(`[data-layers] [role="treeitem"][data-row="${tag}"]`).nth(nth);

const tags = async (): Promise<string> => outlineOf(await body());

/** The nth child of the page, as the source has it now. */
const child = async (index: number): Promise<Layer | undefined> => {
  const children = await body();

  return children[index];
};

const shot = async (name: string): Promise<void> => {
  if (SHOTS === undefined) {
    return;
  }

  await mkdir(SHOTS, { recursive: true });
  // Without their transitions, a theme switch is photographed as it ends.
  await page.screenshot({ animations: "disabled", path: path.join(SHOTS, `${name}.png`) });
};

let start = "";

test("a new page artboard appears, selected, with its title", async () => {
  await page.goto(`${app.url}/sample`, { waitUntil: "load" });
  await page.waitForFunction(() => window.__studio && window.__studio.hosts.size > 0, null, {
    timeout: 120_000,
  });
  start = await project();

  await page.getByRole("button", { name: "Artboard" }).click();
  await page.getByRole("menuitem", { name: /^Page/u }).click();

  await expect.poll(() => page.evaluate(() => window.__studio.selected().id)).toBe("page");
  await expect.poll(source).toContain(">Page<");

  // Zoom in on the new board so its elements have room for the pointer.
  await expect.poll(() => board().locator("iframe[title]").count()).toBe(1);
  const at = await board().boundingBox();
  await page.mouse.move((at?.x ?? 0) + 4, (at?.y ?? 0) + 30);
  await page.keyboard.down("Control");

  // One wheel step of this size is the zoom a 1440 wide board needs to fill
  // the canvas; the point under the pointer stays where it is.
  const zoom = await board().evaluate(
    (element) =>
      element.getBoundingClientRect().width / Number(element.style.width.replace("px", "")),
  );

  await page.mouse.wheel(0, -200 * Math.log(0.6 / zoom));
  await page.keyboard.up("Control");
}, 180_000);

test("elements are inserted where the selection says, ready to type", async () => {
  await insert("heading");
  await type("Fjord news");
  await insert("text");
  await type("Boats leave hourly.");
  await insert("button");
  await type("Buy ticket");

  // Up to the page itself, then a row at its end with two boxes in it.
  await page.keyboard.press("Escape");
  await selected();
  await insert("row");
  await selected();
  await insert("box");
  await selected();
  await page.keyboard.press("Escape");
  await selected();
  await insert("box");
  await selected();

  expect(await tags()).toBe("h1 h2 p button div(div div)");
  await shot("built-light");
}, 180_000);

test("the layers list reorders by keyboard and by dragging", async () => {
  await row("h2").focus();
  await page.keyboard.press("Alt+ArrowDown");
  await expect.poll(tags).toBe("h1 p h2 button div(div div)");

  // Drag the heading's row back above the paragraph.
  const from = await row("h2").boundingBox();
  const to = await row("p").boundingBox();
  await page.mouse.move((from?.x ?? 0) + 60, (from?.y ?? 0) + 14);
  await page.mouse.down();
  await page.mouse.move((to?.x ?? 0) + 60, (to?.y ?? 0) + 4, { steps: 8 });
  await expect.poll(() => page.locator("[data-layers] [data-drop-line]").count()).toBe(1);
  await page.mouse.up();
  await expect.poll(tags).toBe("h1 h2 p button div(div div)");
}, 120_000);

test("dragging on the canvas reorders among siblings in one edit; Escape cancels", async () => {
  const before = await source();
  const siblings = await body();
  await click(siblings[3]);

  const button = await onCanvas(siblings[3]);
  const heading = await onCanvas(siblings[1]);

  const drag = async (): Promise<void> => {
    await page.mouse.move(button.x + button.width / 2, button.y + button.height / 2);
    await page.mouse.down();
    await page.mouse.move(heading.x + 20, heading.y + 3, { steps: 10 });
    await expect.poll(() => board().locator("[data-drop-line]").count()).toBe(1);
  };

  await drag();
  await shot("drag-light");
  await page.keyboard.press("Escape");
  await page.mouse.up();
  await selected();
  expect(await source()).toBe(before);

  await drag();
  await page.mouse.up();
  await expect.poll(tags).toBe("h1 button h2 p div(div div)");
  await selected();

  // One step back is the whole drag.
  await page.keyboard.press("Control+z");
  await expect.poll(source).toBe(before);
  await page.keyboard.press("Control+Shift+z");
  await expect.poll(tags).toBe("h1 button h2 p div(div div)");
}, 180_000);

test("a handle resizes and the panel styles the selected element", async () => {
  const container = await child(4);
  await click(container?.children[0]);
  const before = await source();

  const handle = await board().locator('[data-handle-edge="se"]').boundingBox();
  await page.mouse.move((handle?.x ?? 0) + 4, (handle?.y ?? 0) + 4);
  await page.mouse.down();
  await page.mouse.move((handle?.x ?? 0) + 44, (handle?.y ?? 0) + 34, { steps: 8 });
  await expect.poll(() => board().locator("[data-ghost]").count()).toBe(1);
  // Nothing is written until the pointer lets go.
  expect(await source()).toBe(before);
  await page.mouse.up();
  await expect.poll(source).toMatch(/width: \d+/u);
  await expect.poll(source).toMatch(/height: \d+/u);
  await selected();

  await click(await child(2));
  const size = page.getByRole("region", { name: "Text style" }).locator('input[name="fontSize"]');
  await size.fill("56");
  await size.press("Tab");
  await expect.poll(source).toContain("fontSize: 56");

  await page
    .getByRole("group", { name: "Align text" })
    .getByRole("button", { name: "Center" })
    .click();
  await expect.poll(source).toContain('textAlign: "center"');
  await selected();
}, 180_000);

test("the keyboard duplicates, copies and removes", async () => {
  await click(await child(2));
  await page.keyboard.press("Control+d");
  await expect.poll(tags).toBe("h1 button h2 h2 p div(div div)");
  await selected();
  await page.keyboard.press("Delete");
  await expect.poll(tags).toBe("h1 button h2 p div(div div)");

  await click(await child(1));
  await page.keyboard.press("Control+c");
  await page.keyboard.press("Control+v");
  await expect.poll(tags).toBe("h1 button button h2 p div(div div)");
  await selected();
  await page.keyboard.press("Control+x");
  await expect.poll(tags).toBe("h1 button h2 p div(div div)");

  // Typing in a field never runs a shortcut.
  await click(await child(2));
  const size = page.getByRole("region", { name: "Text style" }).locator('input[name="fontSize"]');
  await size.focus();
  await page.keyboard.press("Backspace");
  await size.press("Escape");
  expect(await tags()).toBe("h1 button h2 p div(div div)");
  // Escape gave the edit up.
  await expect.poll(() => size.inputValue()).toBe("56");
  expect(await source()).toContain("fontSize: 56");
  await shot("styled-light");

  await page.getByRole("button", { name: "Switch to dark theme" }).click();
  await shot("styled-dark");
  await page.getByRole("button", { name: "Keyboard shortcuts" }).click();
  await shot("shortcuts-dark");
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Switch to light theme" }).click();
}, 180_000);

test("undo returns the project to the bytes it started from", async () => {
  const undo = page.locator("[data-undo]");

  await page.locator("h1").first().click();

  /* oxlint-disable eslint/no-await-in-loop -- one undo at a time, as a person does. */
  for (let step = 0; step < 80 && (await undo.isEnabled()); step += 1) {
    await page.keyboard.press("Control+z");
  }
  /* oxlint-enable eslint/no-await-in-loop */

  await expect.poll(project).toBe(start);
}, 180_000);

test("the page never threw", () => {
  expect(problems).toEqual([]);
});
