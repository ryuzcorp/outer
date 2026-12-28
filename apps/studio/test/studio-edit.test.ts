import { mkdir, readFile } from "node:fs/promises";
import path from "node:path";

import { diffToEdits } from "areia/live";
import { readLayers, readStyle, setStyles } from "areia/source";
import type { Layer } from "areia/source";
import { unzipSync } from "fflate";
import { chromium } from "playwright";
import type { Browser, Locator, Page } from "playwright";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";

import { boardOf, click, onCanvas, outlined, zoomTo } from "./canvas-driver.ts";
import type { Target } from "./canvas-driver.ts";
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

const sourceOf = (file: string): Promise<string> =>
  page.evaluate((name) => String(window.__studio.state().files.get(name) ?? ""), file);

const source = (): Promise<string> => sourceOf(FILE);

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

const target = (): Target => ({ artboard: "page", file: FILE, page });
const board = (): Locator => boardOf(target());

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
  await outlined(target());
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

const capture = async (name: string): Promise<void> => {
  // Without their transitions, a theme switch is photographed as it ends.
  await page.screenshot({ animations: "disabled", path: path.join(SHOTS ?? "", `${name}.png`) });
};

/** Flip the theme without a pointer, so open menus and drags stay as they are. */
const flipTheme = (): Promise<void> =>
  page.locator('[aria-label^="Switch to"]').dispatchEvent("click");

/** The same moment in both themes. */
const shot = async (name: string): Promise<void> => {
  if (SHOTS === undefined) {
    return;
  }

  await mkdir(SHOTS, { recursive: true });
  await capture(`${name}-light`);
  await flipTheme();
  await capture(`${name}-dark`);
  await flipTheme();
};

let start = "";

test("a new page artboard appears, selected, with its title", async () => {
  await page.goto(`${app.url}/sample`, { waitUntil: "load" });
  await page.waitForFunction(() => window.__studio && window.__studio.hosts.size > 0, null, {
    timeout: 120_000,
  });
  start = await project();

  await page.getByRole("button", { name: "Artboard" }).click();
  await shot("artboard-menu");
  await page.getByRole("menuitem", { name: /^Page/u }).click();

  await expect.poll(() => page.evaluate(() => window.__studio.selected().id)).toBe("page");
  await expect.poll(source).toContain(">Page<");

  // Zoom in on the new board so its elements have room for the pointer.
  await expect.poll(() => board().locator("iframe[title]").count()).toBe(1);
  await zoomTo(target(), 0.6);
  await shot("artboard-properties");
  await page.getByRole("button", { name: "Hide layers" }).click();
  await shot("layers-hidden");
  await page.getByRole("button", { name: "Show layers" }).click();
  await page.getByRole("button", { name: "More elements" }).click();
  await shot("more-menu");
  await page.keyboard.press("Escape");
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
  await outlined(target());
  await insert("row");
  await outlined(target());
  await insert("box");
  await outlined(target());
  await page.keyboard.press("Escape");
  await outlined(target());
  await insert("box");
  await outlined(target());

  expect(await tags()).toBe("h1 h2 p button div(div div)");
  await shot("built");
}, 180_000);

test("the layers list reorders by keyboard and by dragging", async () => {
  await row("h2").click();
  await page.keyboard.press("Alt+ArrowDown");
  await expect.poll(tags).toBe("h1 p h2 button div(div div)");

  // Drag the heading's row back above the paragraph.
  const from = await row("h2").boundingBox();
  const to = await row("p").boundingBox();
  await page.mouse.move((from?.x ?? 0) + 60, (from?.y ?? 0) + 14);
  await page.mouse.down();
  await page.mouse.move((to?.x ?? 0) + 60, (to?.y ?? 0) + 4, { steps: 8 });
  await expect.poll(() => page.locator("[data-layers] [data-drop-line]").count()).toBe(1);
  await shot("layers-drag");
  await page.mouse.up();
  await expect.poll(tags).toBe("h1 h2 p button div(div div)");
}, 120_000);

test("dragging on the canvas reorders among siblings in one edit; Escape cancels", async () => {
  const before = await source();
  const siblings = await body();
  await click(target(), siblings[3]);

  const button = await onCanvas(target(), siblings[3]);
  const heading = await onCanvas(target(), siblings[1]);

  const drag = async (): Promise<void> => {
    await page.mouse.move(button.x + button.width / 2, button.y + button.height / 2);
    await page.mouse.down();
    await page.mouse.move(heading.x + 20, heading.y + 3, { steps: 10 });
    await expect.poll(() => board().locator("[data-drop-line]").count()).toBe(1);
  };

  await drag();
  await shot("canvas-drag");
  await page.keyboard.press("Escape");
  await page.mouse.up();
  await outlined(target());
  expect(await source()).toBe(before);

  await drag();
  await page.mouse.up();
  await expect.poll(tags).toBe("h1 button h2 p div(div div)");
  await outlined(target());

  // One step back is the whole drag.
  await page.keyboard.press("Control+z");
  await expect.poll(source).toBe(before);
  await page.keyboard.press("Control+Shift+z");
  await expect.poll(tags).toBe("h1 button h2 p div(div div)");
}, 180_000);

test("a handle resizes and the panel styles the selected element", async () => {
  const container = await child(4);
  await click(target(), container?.children[0]);
  const before = await source();

  const handle = await board().locator('[data-handle-edge="se"]').boundingBox();
  await page.mouse.move((handle?.x ?? 0) + 4, (handle?.y ?? 0) + 4);
  await page.mouse.down();
  await page.mouse.move((handle?.x ?? 0) + 44, (handle?.y ?? 0) + 34, { steps: 8 });
  await expect.poll(() => board().locator("[data-ghost]").count()).toBe(1);
  await shot("resize");
  // Nothing is written until the pointer lets go.
  expect(await source()).toBe(before);
  await page.mouse.up();
  await expect.poll(source).toMatch(/width: \d+/u);
  await expect.poll(source).toMatch(/height: \d+/u);
  await outlined(target());

  await click(target(), await child(2));
  const size = page.getByRole("region", { name: "Text style" }).locator('input[name="fontSize"]');
  await size.fill("56");
  await size.press("Tab");
  await expect.poll(source).toContain("fontSize: 56");

  await page
    .getByRole("group", { name: "Align text" })
    .getByRole("button", { name: "Center" })
    .click();
  await expect.poll(source).toContain('textAlign: "center"');
  await outlined(target());
}, 180_000);

test("the keyboard duplicates, copies and removes", async () => {
  await click(target(), await child(2));
  await page.keyboard.press("Control+d");
  await expect.poll(tags).toBe("h1 button h2 h2 p div(div div)");
  await outlined(target());
  await page.keyboard.press("Delete");
  await expect.poll(tags).toBe("h1 button h2 p div(div div)");

  await click(target(), await child(1));
  await page.keyboard.press("Control+c");
  await page.keyboard.press("Control+v");
  await expect.poll(tags).toBe("h1 button button h2 p div(div div)");
  await outlined(target());
  await page.keyboard.press("Control+x");
  await expect.poll(tags).toBe("h1 button h2 p div(div div)");

  // Copies of a container go beside it, however often, never into it.
  await row("div", 1).click();
  await page.keyboard.press("Control+c");
  await page.keyboard.press("Control+v");
  await expect.poll(tags).toBe("h1 button h2 p div(div div) div(div div)");
  await page.keyboard.press("Control+v");
  await expect.poll(tags).toBe("h1 button h2 p div(div div) div(div div) div(div div)");
  // Another container, here the first one inside it, takes the copy.
  await row("div", 2).click();
  await page.keyboard.press("Control+v");
  await expect
    .poll(tags)
    .toBe("h1 button h2 p div(div(div(div div)) div) div(div div) div(div div)");
  await page.keyboard.press("Control+z");
  await page.keyboard.press("Control+z");
  await page.keyboard.press("Control+z");
  await expect.poll(tags).toBe("h1 button h2 p div(div div)");

  // Typing in a field never runs a shortcut.
  await click(target(), await child(2));
  const size = page.getByRole("region", { name: "Text style" }).locator('input[name="fontSize"]');
  await size.focus();
  await page.keyboard.press("Backspace");
  await size.press("Escape");
  expect(await tags()).toBe("h1 button h2 p div(div div)");
  // Escape gave the edit up.
  await expect.poll(() => size.inputValue()).toBe("56");
  expect(await source()).toContain("fontSize: 56");
  await shot("styled");
  await page.getByRole("button", { name: "Keyboard shortcuts" }).click();
  await shot("shortcuts");
  await page.keyboard.press("Escape");
}, 180_000);

test("Escape steps up to the parent element and then deselects", async () => {
  const [pageRoot] = readLayers(await source());
  const container = pageRoot?.children[4];
  const inner = container?.children[0];
  await click(target(), inner);

  await page.keyboard.press("Escape");
  await expect
    .poll(() => page.evaluate(() => window.__studio.selected().element?.source.start))
    .toBe(container?.start);
  await outlined(target());

  await page.keyboard.press("Escape");
  await expect
    .poll(() => page.evaluate(() => window.__studio.selected().element?.source.start))
    .toBe(pageRoot?.start);
  await outlined(target());

  await page.keyboard.press("Escape");
  await expect.poll(() => page.evaluate(() => window.__studio.selected().element)).toBeNull();
  await expect.poll(() => board().locator("[data-selection]").count()).toBe(0);
  expect(await page.evaluate(() => window.__studio.selected().id)).toBe("page");
}, 120_000);

test("Enter edits the selected text element", async () => {
  await click(target(), await child(3));
  expect(await board().locator("[data-text-overlay]").count()).toBe(0);

  await page.keyboard.press("Enter");
  await type("Ferries run all night.");
  expect(await board().locator("[data-text-overlay]").count()).toBe(0);
}, 120_000);

test("Shift-resize keeps the element's proportions", async () => {
  const container = await child(4);
  const box = container?.children[1];
  await click(target(), box);

  // Give the box a clear 2:1 starting size with no padding so the ratio is unambiguous.
  const sizeRegion = page.getByRole("region", { name: "Size" });
  const widthInput = sizeRegion.locator('input[name="width"]');
  const heightInput = sizeRegion.locator('input[name="height"]');
  const layoutRegion = page.getByRole("region", { name: "Layout" });
  const paddingInput = layoutRegion.locator('input[name="padding"]');
  await widthInput.fill("200");
  await widthInput.press("Tab");
  await heightInput.fill("100");
  await heightInput.press("Tab");
  await paddingInput.fill("0");
  await paddingInput.press("Tab");
  await expect.poll(source).toContain("width: 200");
  await expect.poll(source).toContain("height: 100");

  const updatedContainer = await child(4);
  const updated = updatedContainer?.children[1];
  await click(target(), updated);
  const before = await onCanvas(target(), updated);
  const beforeRatio = before.width / before.height;

  const handle = await board().locator('[data-handle-edge="se"]').boundingBox();
  await page.mouse.move((handle?.x ?? 0) + 4, (handle?.y ?? 0) + 4);
  await page.mouse.down();
  await page.keyboard.down("Shift");
  // Asymmetric drag: much further horizontally than vertically.
  await page.mouse.move((handle?.x ?? 0) + 94, (handle?.y ?? 0) + 14, { steps: 8 });
  await expect.poll(() => board().locator("[data-ghost]").count()).toBe(1);
  const ghost = await board().locator("[data-ghost]").boundingBox();
  expect(Math.abs((ghost?.width ?? 0) / (ghost?.height ?? 1) - beforeRatio)).toBeLessThan(0.05);
  await page.mouse.up();
  await page.keyboard.up("Shift");

  const readSize = async (): Promise<{ width: number; height: number }> => {
    const code = await source();
    const layer = readLayers(code)[0]?.children[4]?.children[1];
    let width = 0;
    let height = 0;

    for (const id of layer?.styles ?? []) {
      for (const entry of readStyle(code, id)) {
        if (entry.property === "width") {
          width = Number(entry.value);
        } else if (entry.property === "height") {
          height = Number(entry.value);
        }
      }
    }

    return { height, width };
  };

  await expect
    .poll(async () => {
      const size = await readSize();

      return size.width;
    })
    .toBeGreaterThan(220);
  const after = await readSize();
  expect(after.height).toBeGreaterThan(110);
  expect(Math.abs(after.width / after.height - beforeRatio)).toBeLessThan(0.05);
  await outlined(target());
}, 180_000);

test("arrow keys nudge a positioned element by 1 and by 10 with Shift", async () => {
  // Position the second box absolutely so arrow nudging applies to it.
  const before = await source();
  const rowContainer = await child(4);
  const boxLayer = rowContainer?.children[1];

  if (!boxLayer) {
    throw new Error("missing box to position");
  }

  const next = setStyles(before, boxLayer.start, {
    left: 600,
    position: "absolute",
    top: 400,
  }).source;

  const edits = diffToEdits(FILE, before, next);
  await page.evaluate((pending) => window.__studio.text(pending), edits);
  await expect.poll(source).toContain('position: "absolute"');

  const positionedRow = await child(4);
  const positioned = positionedRow?.children[1];
  await click(target(), positioned);

  const pos = async (): Promise<{ left: number; top: number }> => {
    const code = await source();
    const layer = readLayers(code)[0]?.children[4]?.children[1];
    let left = Number.NaN;
    let top = Number.NaN;

    for (const id of layer?.styles ?? []) {
      for (const entry of readStyle(code, id)) {
        if (entry.property === "left") {
          left = Number(entry.value);
        } else if (entry.property === "top") {
          top = Number(entry.value);
        }
      }
    }

    return { left, top };
  };

  expect(await pos()).toEqual({ left: 600, top: 400 });

  await page.keyboard.press("ArrowRight");
  await expect.poll(pos).toEqual({ left: 601, top: 400 });

  await page.keyboard.press("ArrowDown");
  await expect.poll(pos).toEqual({ left: 601, top: 401 });

  await page.keyboard.press("Shift+ArrowRight");
  await expect.poll(pos).toEqual({ left: 611, top: 401 });

  await page.keyboard.press("Shift+ArrowUp");
  await expect.poll(pos).toEqual({ left: 611, top: 391 });

  await page.keyboard.press("ArrowLeft");
  await expect.poll(pos).toEqual({ left: 610, top: 391 });

  await page.keyboard.press("Shift+ArrowDown");
  await expect.poll(pos).toEqual({ left: 610, top: 401 });

  await page.keyboard.press("Shift+ArrowLeft");
  await expect.poll(pos).toEqual({ left: 600, top: 401 });

  await page.keyboard.press("ArrowUp");
  await expect.poll(pos).toEqual({ left: 600, top: 400 });

  // Flowing elements ignore arrow nudges.
  await click(target(), await child(2));
  const snapshot = await source();
  await page.keyboard.press("ArrowRight");
  await page.keyboard.press("Shift+ArrowDown");
  expect(await source()).toBe(snapshot);
}, 180_000);

test("copy, cut and paste move elements between artboards, and Delete removes elements and artboards", async () => {
  await page.getByRole("button", { name: "Artboard" }).click();
  await page.getByRole("menuitem", { name: /^Page/u }).click();

  await expect.poll(() => page.evaluate(() => window.__studio.selected().id)).not.toBe("page");

  const second = await page.evaluate(() => {
    const { id } = window.__studio.selected();
    const entry = window.__studio.state().manifest.artboards.find((item) => item.id === id);

    return entry ? { file: entry.file, id: entry.id } : null;
  });

  if (!second) {
    throw new Error("second artboard was not created");
  }

  const secondTarget: Target = { artboard: second.id, file: second.file, page };
  await expect.poll(() => boardOf(secondTarget).locator("iframe[title]").count()).toBe(1);
  await zoomTo(secondTarget, 0.6);

  // Switch back to the first artboard, copy its styled heading, and paste it on the second.
  await page
    .locator('[data-layers] [role="treeitem"]', { hasText: /^Page$/u })
    .first()
    .click();
  await expect.poll(() => page.evaluate(() => window.__studio.selected().id)).toBe("page");
  await click(target(), await child(2));
  await page.keyboard.press("Control+c");

  await page
    .locator('[data-layers] [role="treeitem"]', { hasText: /^Page 2$/u })
    .first()
    .click();
  await expect.poll(() => page.evaluate(() => window.__studio.selected().id)).toBe(second.id);
  await expect.poll(() => boardOf(secondTarget).locator("iframe[title]").count()).toBe(1);
  await page.keyboard.press("Control+v");
  await expect.poll(() => sourceOf(second.file)).toContain(">Fjord news<");
  await expect.poll(() => sourceOf(second.file)).toContain("fontSize: 56");
  // Copy left the original on the first artboard.
  expect(await source()).toContain(">Fjord news<");

  // Cut the button from the first artboard and paste it onto the second.
  await page
    .locator('[data-layers] [role="treeitem"]', { hasText: /^Page$/u })
    .first()
    .click();
  await expect.poll(() => page.evaluate(() => window.__studio.selected().id)).toBe("page");
  await click(target(), await child(1));
  await page.keyboard.press("Control+x");
  await expect.poll(source).not.toContain(">Buy ticket<");

  await page
    .locator('[data-layers] [role="treeitem"]', { hasText: /^Page 2$/u })
    .first()
    .click();
  await expect.poll(() => page.evaluate(() => window.__studio.selected().id)).toBe(second.id);
  await expect.poll(() => boardOf(secondTarget).locator("iframe[title]").count()).toBe(1);
  await page.keyboard.press("Control+v");
  await expect.poll(() => sourceOf(second.file)).toContain(">Buy ticket<");

  // Delete removes the selected element, keeping the artboard.
  const secondChildren = readLayers(await sourceOf(second.file))[0]?.children ?? [];
  const pastedButton = secondChildren.find((layer) => layer.tag === "button");
  await click(secondTarget, pastedButton);
  // A second `down` without an `up` is the repeat of a held key.
  await page.keyboard.down("Delete");
  await expect.poll(() => sourceOf(second.file)).not.toContain(">Buy ticket<");
  await page.keyboard.down("Delete");
  await page.keyboard.up("Delete");
  await expect
    .poll(() => page.evaluate(() => window.__studio.selected()))
    .toEqual({ element: null, id: second.id });

  // Delete with only the artboard selected removes the artboard itself.
  const hasSecond = (): Promise<boolean> =>
    page.evaluate(
      (id) => window.__studio.state().manifest.artboards.some((item) => item.id === id),
      second.id,
    );

  await page.keyboard.press("Delete");
  await expect
    .poll(() => page.locator("header").textContent())
    .toContain("Select something to delete.");
  expect(await hasSecond()).toBe(true);
  await boardOf(secondTarget).locator("[data-handle]").click();
  await page.keyboard.press("Delete");
  await expect.poll(hasSecond).toBe(false);
  expect(await sourceOf(second.file)).toBe("");

  // Undo restores the artboard, and Delete on its row in Layers removes it too.
  await page.keyboard.press("Control+z");
  await expect.poll(hasSecond).toBe(true);

  const secondRow = page
    .locator('[data-layers] [role="treeitem"]', { hasText: /^Page 2$/u })
    .first();

  // The keys standing on its row is not choosing it.
  await secondRow.focus();
  await page.keyboard.press("Delete");
  await expect.poll(header).toContain("Select something to delete.");
  expect(await hasSecond()).toBe(true);
  await secondRow.click();
  await page.keyboard.press("Delete");
  await expect.poll(hasSecond).toBe(false);
}, 180_000);

test("undo returns the project to the bytes it started from", async () => {
  const undo = page.locator("[data-undo]");

  await page.locator("h1").first().click();

  /* oxlint-disable eslint/no-await-in-loop -- one undo at a time, as a person does. */
  for (let step = 0; step < 140 && (await undo.isEnabled()); step += 1) {
    await page.keyboard.press("Control+z");
  }
  /* oxlint-enable eslint/no-await-in-loop */

  await expect.poll(project).toBe(start);
}, 180_000);

test("resizing a padded bordered box matches the ghost at every zoom and agrees with the panel", async () => {
  await page.getByRole("button", { name: "Artboard" }).click();
  await page.getByRole("menuitem", { name: /^Image/u }).click();
  await expect.poll(() => page.evaluate(() => window.__studio.selected().id)).toBe("image");
  const imgTarget: Target = { artboard: "image", file: "images/image.tsx", page };
  await expect.poll(() => boardOf(imgTarget).locator("iframe[title]").count()).toBe(1);

  const imgSource = (): Promise<string> =>
    page.evaluate(() => String(window.__studio.state().files.get("images/image.tsx") ?? ""));

  const measureSelected = async (): Promise<{ width: number; height: number }> => {
    const startAt = await page.evaluate(() => window.__studio.selected().element?.source.start);

    const node = page
      .frameLocator('[data-artboard="image"] iframe[title]')
      .locator(`[data-areia-source="images/image.tsx:${String(startAt)}"]`);

    await expect.poll(() => node.count(), { timeout: 30_000 }).toBe(1);

    return node.evaluate((el) => {
      const rect = el.getBoundingClientRect();

      return { height: Math.round(rect.height), width: Math.round(rect.width) };
    });
  };

  await insert("box");
  await outlined(imgTarget);

  // First test panel size typing on a freshly inserted box (padding 24, border 1, no boxSizing yet).
  const sizeRegion = page.getByRole("region", { name: "Size" });
  const widthInput = sizeRegion.locator('input[name="width"]');
  const heightInput = sizeRegion.locator('input[name="height"]');
  const untyped = await measureSelected();
  await widthInput.fill("320");
  await widthInput.press("Tab");
  // Typing one side leaves the other as big as it was.
  await expect.poll(measureSelected).toEqual({ height: untyped.height, width: 320 });
  await heightInput.fill("220");
  await heightInput.press("Tab");
  await expect.poll(imgSource).toContain("width: 320");
  await expect.poll(imgSource).toContain("height: 220");
  await outlined(imgTarget);
  await expect.poll(measureSelected).toEqual({ height: 220, width: 320 });
  expect(await widthInput.inputValue()).toBe("320");
  expect(await heightInput.inputValue()).toBe("220");

  // Delete the first box and insert a fresh one centered in the Image artboard
  // to test handle drags at 100%, 10% and 400% zoom.
  await page.locator("h1").first().click();
  await page.keyboard.press("Delete");
  await insert("box");
  await outlined(imgTarget);
  await page.evaluate(() => {
    window.__studio.setZoom(1);
    window.__studio.panTo("image");
  });
  await outlined(imgTarget);
  // Pan the handle into the open middle of the stage, away from the insert bar.
  await page.mouse.move(700, 400);
  await page.mouse.wheel(0, 420);

  const zoomAtHandle = async (targetZoom: number): Promise<void> => {
    const card = boardOf(imgTarget);
    const handle = await card.locator('[data-handle-edge="se"]').boundingBox();

    const current = await card.evaluate(
      (el) => el.getBoundingClientRect().width / Number(el.style.width.replace("px", "")),
    );

    await page.mouse.move((handle?.x ?? 0) + 4, (handle?.y ?? 0) + 4);
    await page.keyboard.down("Control");
    await page.mouse.wheel(0, -200 * Math.log(targetZoom / current));
    await page.keyboard.up("Control");
  };

  for (const [zoom, dx, dy] of [
    [1, 40, 30],
    [0.1, 6, 5],
    [4, 80, 60],
  ] as const) {
    // oxlint-disable-next-line eslint/no-await-in-loop -- sequential zoom levels on one box.
    await zoomAtHandle(zoom);
    // oxlint-disable-next-line eslint/no-await-in-loop -- wait for outline at new zoom.
    await outlined(imgTarget);
    // oxlint-disable-next-line eslint/no-await-in-loop -- measure handle box.
    const handle = await boardOf(imgTarget).locator('[data-handle-edge="se"]').boundingBox();
    // oxlint-disable-next-line eslint/no-await-in-loop -- drag gesture.
    await page.mouse.move((handle?.x ?? 0) + 4, (handle?.y ?? 0) + 4);
    // oxlint-disable-next-line eslint/no-await-in-loop -- drag gesture.
    await page.mouse.down();
    // oxlint-disable-next-line eslint/no-await-in-loop -- drag gesture.
    await page.mouse.move((handle?.x ?? 0) + 4 + dx, (handle?.y ?? 0) + 4 + dy, { steps: 6 });
    const ghost = boardOf(imgTarget).locator("[data-ghost]");
    // oxlint-disable-next-line eslint/no-await-in-loop -- wait for ghost.
    await expect.poll(() => ghost.count()).toBe(1);
    // oxlint-disable-next-line eslint/no-await-in-loop -- read ghost size label.
    const label = (await ghost.textContent()) ?? "";
    const match = /(?<w>\d+)\s*×\s*(?<h>\d+)/u.exec(label);
    const expected = { height: Number(match?.groups?.["h"]), width: Number(match?.groups?.["w"]) };
    // oxlint-disable-next-line eslint/no-await-in-loop -- finish drag.
    await page.mouse.up();
    // oxlint-disable-next-line eslint/no-await-in-loop -- wait for commit.
    await expect.poll(imgSource).toContain(`width: ${String(expected.width)}`);
    // oxlint-disable-next-line eslint/no-await-in-loop -- wait for outline after reload.
    await outlined(imgTarget);
    // oxlint-disable-next-line eslint/no-await-in-loop -- measured size must equal ghost size.
    await expect.poll(measureSelected).toEqual(expected);
    // oxlint-disable-next-line eslint/no-await-in-loop -- panel values must agree.
    expect(await widthInput.inputValue()).toBe(String(expected.width));
    // oxlint-disable-next-line eslint/no-await-in-loop -- panel values must agree.
    expect(await heightInput.inputValue()).toBe(String(expected.height));
  }
}, 180_000);

test("inserting and pasting place elements after shapes, br headlines and childless components", async () => {
  const insertMore = async (name: string): Promise<void> => {
    await page.getByRole("button", { name: "More elements" }).click();
    await page.getByRole("menuitem", { exact: true, name }).click();
  };

  const imgTarget: Target = { artboard: "image", file: "images/image.tsx", page };

  const imgOutline = async (): Promise<string> => {
    const code = await page.evaluate(() =>
      String(window.__studio.state().files.get("images/image.tsx") ?? ""),
    );

    return outlineOf(readLayers(code)[0]?.children ?? []);
  };

  // Start clean on the Image artboard: select root, insert Circle then Text, then Line then Button.
  await page.evaluate(() => {
    window.__studio.setZoom(0.5);
    window.__studio.center("image");
  });
  await expect.poll(() => boardOf(imgTarget).locator("iframe[title]").count()).toBe(1);

  await insertMore("Circle");
  await outlined(imgTarget);
  await insert("text");
  const overlay = boardOf(imgTarget).locator("[data-text-overlay]");
  await expect.poll(() => overlay.count(), { timeout: 30_000 }).toBe(1);
  await page.keyboard.press("Enter");
  await expect.poll(() => overlay.count()).toBe(0);
  await outlined(imgTarget);
  // Circle must stay empty: the paragraph goes after it, never inside it.
  expect(await imgOutline()).not.toContain("div(p)");

  await insertMore("Line");
  await outlined(imgTarget);
  await insert("button");
  await expect.poll(() => overlay.count(), { timeout: 30_000 }).toBe(1);
  await page.keyboard.press("Enter");
  await expect.poll(() => overlay.count()).toBe(0);
  await outlined(imgTarget);
  expect(await imgOutline()).not.toContain("div(button)");

  // Paste with the Circle selected also goes after it, never inside it.
  await page.keyboard.press("Control+c");

  const circleLayer = readLayers(
    await page.evaluate(() => String(window.__studio.state().files.get("images/image.tsx") ?? "")),
  )[0]?.children.at(-4);

  await click(imgTarget, circleLayer);
  await page.keyboard.press("Control+v");
  await outlined(imgTarget);
  expect(await imgOutline()).not.toContain("div(button)");

  // Bug 11: Poster: launch headline contains <br />. Insert Text, Box, Button and Paste go after it.
  const launchTarget: Target = { artboard: "poster-launch", file: "posters/launch.tsx", page };

  const launchOutline = async (): Promise<string> => {
    const code = await page.evaluate(() =>
      String(window.__studio.state().files.get("posters/launch.tsx") ?? ""),
    );

    return outlineOf(readLayers(code)[0]?.children ?? []);
  };

  await page.evaluate(() => {
    window.__studio.setZoom(0.4);
    window.__studio.center("poster-launch");
  });
  await expect.poll(() => boardOf(launchTarget).locator("iframe[title]").count()).toBe(1);

  const selectHeadline = async (): Promise<void> => {
    const code = await page.evaluate(() =>
      String(window.__studio.state().files.get("posters/launch.tsx") ?? ""),
    );

    const headline = readLayers(code)[0]?.children.find((item) => item.children.length > 0);
    await click(launchTarget, headline);
  };

  const launchOverlay = boardOf(launchTarget).locator("[data-text-overlay]");

  await selectHeadline();
  await insert("text");
  await expect.poll(() => launchOverlay.count(), { timeout: 30_000 }).toBe(1);
  await page.keyboard.press("Enter");
  await expect.poll(() => launchOverlay.count()).toBe(0);
  await expect.poll(launchOutline).not.toContain("p(br p)");
  expect(await launchOutline()).toContain("p(br) p");

  await selectHeadline();
  await insert("box");
  await outlined(launchTarget);
  await expect.poll(launchOutline).toContain("p(br) div");

  await selectHeadline();
  await insert("button");
  await expect.poll(() => launchOverlay.count(), { timeout: 30_000 }).toBe(1);
  await page.keyboard.press("Enter");
  await expect.poll(() => launchOverlay.count()).toBe(0);
  expect(await launchOutline()).not.toContain("p(br button)");
  expect(await launchOutline()).toContain("p(br) button");

  // Paste while the <br> headline is selected also goes after it.
  await page.keyboard.press("Control+c");
  await selectHeadline();
  await page.keyboard.press("Control+v");
  await outlined(launchTarget);
  expect(await launchOutline()).toContain("p(br) button button");

  // Selecting the <br> child itself in Layers and inserting a Box falls back to the end of the artboard.
  await page.locator('[data-layers] [role="treeitem"][data-row="br"]').first().click();
  const beforeFallback = await launchOutline();
  await insert("box");
  await expect.poll(launchOutline).toBe(`${beforeFallback} div`);
  expect(await page.evaluate(() => window.__studio.note())).toBe("");

  // A component without children (such as Nav on Landing) is not a container: insert goes after it.
  await page.evaluate(() => {
    window.__studio.setZoom(0.4);
    window.__studio.center("landing");
  });

  const landingOutline = async (): Promise<string> => {
    const code = await page.evaluate(() =>
      String(window.__studio.state().files.get("pages/landing.tsx") ?? ""),
    );

    return outlineOf(readLayers(code)[0]?.children ?? []);
  };

  await page.locator('[data-layers] [role="treeitem"][data-row="Nav"]').first().click();
  await insert("box");
  await expect.poll(landingOutline).toMatch(/^Nav div\b/u);
  expect(await landingOutline()).not.toContain("Nav(div)");
}, 180_000);

const overlay = (): Locator => board().locator("[data-text-overlay]");

/** A fresh sample with a new page artboard, near enough to point at. */
const newPage = async (): Promise<void> => {
  await page.goto(`${app.url}/sample`, { waitUntil: "load" });
  await page.waitForFunction(() => window.__studio && window.__studio.hosts.size > 0, null, {
    timeout: 120_000,
  });
  await page.getByRole("button", { name: "Artboard" }).click();
  await page.getByRole("menuitem", { name: /^Page/u }).click();
  await expect.poll(() => page.evaluate(() => window.__studio.selected().id)).toBe("page");
  await expect.poll(() => board().locator("iframe[title]").count()).toBe(1);
  await zoomTo(target(), 0.6);
};

const writing = async (): Promise<void> => {
  await expect.poll(() => overlay().count(), { timeout: 60_000 }).toBe(1);
  await expect
    .poll(() => page.evaluate(() => document.activeElement?.matches("[data-text-overlay]")))
    .toBe(true);
};

const closed = (): Promise<void> => expect.poll(() => overlay().count()).toBe(0);

const doubleClick = async (layer: Layer | undefined): Promise<void> => {
  const at = await onCanvas(target(), layer);
  await page.mouse.dblclick(at.x + at.width / 2, at.y + at.height / 2);
  await writing();
};

/** Select all, delete, Enter: the steps that empty a text. */
const empty = async (): Promise<void> => {
  await page.keyboard.press("Control+a");
  await page.keyboard.press("Delete");
  await page.keyboard.press("Enter");
  await closed();
  await outlined(target());
};

const textField = (): Locator => page.locator('[data-panel] textarea[name="text"]');

test("an emptied button or heading can be typed into again, on the canvas and in the panel", async () => {
  await newPage();
  await insert("button");
  await type("Buy");
  await doubleClick(await child(1));
  await empty();
  await expect.poll(source).not.toContain(">Buy<");

  await doubleClick(await child(1));
  await page.keyboard.type("Buy again");
  await page.keyboard.press("Enter");
  await expect.poll(source).toContain(">Buy again<");
  await outlined(target());

  await insert("heading");
  await type("Gone soon");
  await doubleClick(await child(2));
  await empty();
  await expect.poll(source).not.toContain("Gone soon");

  // Nothing is left to double-click, so Enter opens the selected heading.
  await page.keyboard.press("Enter");
  await writing();
  const field = await overlay().boundingBox();
  expect(field?.width).toBeGreaterThan(60);
  await page.keyboard.type("Back");
  await page.keyboard.press("Enter");
  await expect.poll(source).toContain(">Back<");
  await outlined(target());

  await page.keyboard.press("Enter");
  await writing();
  await empty();
  await expect.poll(source).not.toContain(">Back<");
  expect(await textField().inputValue()).toBe("");
  await textField().fill("From the panel");
  await textField().press("Tab");
  await expect.poll(source).toContain(">From the panel<");
}, 180_000);

/** How many separate lines of ink a picture holds. */
const inkLines = (bytes: Buffer): Promise<number> =>
  page.evaluate(async (base64) => {
    const data = Uint8Array.from(atob(base64), (char) => char.codePointAt(0) ?? 0);
    const picture = await createImageBitmap(new Blob([data], { type: "image/png" }));
    const canvas = new OffscreenCanvas(picture.width, picture.height);
    const context = canvas.getContext("2d");
    context?.drawImage(picture, 0, 0);
    const pixels = context?.getImageData(0, 0, picture.width, picture.height).data;

    if (!pixels) {
      return 0;
    }

    let lines = 0;
    let inked = false;

    for (let y = 0; y < picture.height; y += 1) {
      let ink = false;

      for (let x = 0; x < picture.width && !ink; x += 1) {
        const at = (y * picture.width + x) * 4;
        ink = Math.abs((pixels[at] ?? 0) - (pixels[0] ?? 0)) > 64;
      }

      if (ink && !inked) {
        lines += 1;
      }

      inked = ink;
    }

    return lines;
  }, bytes.toString("base64"));

/** Press a button of the export dialog and read what the browser saves. */
const download = async (button: string): Promise<Buffer> => {
  const [saved] = await Promise.all([
    page.waitForEvent("download", { timeout: 60_000 }),
    page.getByRole("button", { exact: true, name: button }).click(),
  ]);

  return readFile(await saved.path());
};

test("typed line breaks stay on the canvas, in the panel, in a picture and in the website", async () => {
  await newPage();
  await insert("text");
  await writing();
  await page.keyboard.type("HIT THE");
  await page.keyboard.press("Shift+Enter");
  await page.keyboard.type("LINE");
  await page.keyboard.press("Enter");
  await closed();
  await expect.poll(source).toContain(String.raw`{"HIT THE\nLINE"}`);
  await outlined(target());

  const shown = async (): Promise<string> => {
    const paragraph = await child(1);

    return page
      .frameLocator('[data-artboard="page"] iframe[title]')
      .locator(`[data-areia-source="${FILE}:${String(paragraph?.start)}"]`)
      .evaluate((element) => (element instanceof HTMLElement ? element.textContent : ""));
  };

  await expect.poll(shown).toBe("HIT THE\nLINE");
  await expect.poll(() => textField().inputValue()).toBe("HIT THE\nLINE");

  await page.keyboard.press("Enter");
  await writing();
  expect(await overlay().inputValue()).toBe("HIT THE\nLINE");
  await page.keyboard.press("Escape");
  await closed();

  await textField().fill("HIT THE\nLINE\nAGAIN");
  await textField().press("Tab");
  await expect.poll(source).toContain(String.raw`{"HIT THE\nLINE\nAGAIN"}`);
  await expect.poll(shown).toBe("HIT THE\nLINE\nAGAIN");

  await page.click("[data-export]");
  // The page's title and the paragraph's three lines.
  expect(await inkLines(await download("Download PNG"))).toBe(4);

  await page.getByRole("tab", { name: "Website" }).click();
  const site = unzipSync(new Uint8Array(await download("Download ZIP")));

  const written = Object.values(site)
    .map((bytes) => new TextDecoder().decode(bytes))
    .find((text) => text.includes("HIT THE"));

  expect(written).toContain(String.raw`{"HIT THE\nLINE\nAGAIN"}`);
  expect(written).toContain('whiteSpace: "pre-line"');
  await page.getByRole("button", { name: "Close" }).click();
}, 180_000);

test("the timeline names an element by its words, not by how they are written", async () => {
  await newPage();
  await insert("heading");
  await writing();
  await page.keyboard.type("<b> {x}");
  await page.keyboard.press("Enter");
  await closed();
  await expect.poll(source).toContain("&#60;b&#62; &#123;x&#125;");
  await outlined(target());

  const timeline = page.getByRole("region", { name: "Timeline" });
  await timeline.getByRole("button", { name: "Animate" }).click();
  const presets = timeline.getByRole("region", { name: "Animations" });
  await expect.poll(() => presets.getByRole("heading").textContent()).toBe("Animate <b> {x}");
  await presets.getByRole("button", { exact: true, name: "Fade" }).click();
  await expect.poll(source).toContain("animationName");

  // The row and the selected bar's heading, once the bar is selected.
  await timeline.locator("[data-bar]").first().click();
  const selected = timeline.getByRole("region", { name: "Selected bar" });
  await expect.poll(() => selected.getByRole("heading").textContent()).toBe("<b> {x}");
  expect(await timeline.textContent()).not.toContain("&#");
}, 180_000);

/** The untouched sample, its landing page open. */
const freshSample = async (): Promise<void> => {
  await page.goto(`${app.url}/sample`, { waitUntil: "load" });
  await page.waitForFunction(() => window.__studio && window.__studio.hosts.size > 0, null, {
    timeout: 120_000,
  });
  await expect.poll(() => row("h1").count(), { timeout: 60_000 }).toBe(1);
};

const landing = (): Promise<string> => sourceOf("pages/landing.tsx");

const hasBoard = (id: string): Promise<boolean> =>
  page.evaluate(
    (wanted) => window.__studio.state().manifest.artboards.some((entry) => entry.id === wanted),
    id,
  );

const selectedTag = (): Promise<string | null> =>
  page.evaluate(() => window.__studio.selected().element?.source.tag ?? null);

const header = (): Promise<string | null> => page.locator("header").textContent();

test("undo brings the selection back, and the artboard goes only once chosen itself", async () => {
  await freshSample();
  await row("h1").click();
  await insert("box");
  await expect.poll(selectedTag).toBe("div");
  await page.keyboard.press("Control+z");
  await expect.poll(selectedTag).toBe("h1");

  await page.keyboard.press("Delete");
  await expect.poll(landing).not.toContain("across the fjords");
  await page.keyboard.press("Delete");
  await expect.poll(header).toContain("Select something to delete.");
  expect(await hasBoard("landing")).toBe(true);

  await page.keyboard.press("Control+z");
  await expect.poll(selectedTag).toBe("h1");

  // Up from the heading, one element at a time, to the artboard itself.
  await page.keyboard.press("Escape");
  await page.keyboard.press("Escape");
  await page.keyboard.press("Escape");
  await expect.poll(selectedTag).toBe(null);
  await page.keyboard.press("Delete");
  await expect.poll(() => hasBoard("landing")).toBe(false);
}, 180_000);

const spanCount = async (): Promise<number> => {
  const code = await landing();

  return code.split("<span").length - 1;
};

test("a held Delete removes only one layers row", async () => {
  await freshSample();
  const before = await spanCount();
  expect(before).toBeGreaterThan(1);

  // The keys stand on the first span; holding Delete removes only one row.
  await row("span").click();
  await page.keyboard.down("Delete");
  await page.keyboard.down("Delete");
  await page.keyboard.up("Delete");
  await expect.poll(spanCount).toBe(before - 1);
}, 180_000);

test("Escape closes the shortcuts popover instead of moving the selection", async () => {
  await freshSample();
  await row("h1").click();
  await expect.poll(selectedTag).toBe("h1");

  const dialog = page.getByRole("dialog");
  await page.getByRole("button", { name: "Keyboard shortcuts" }).click();
  await expect.poll(() => dialog.count()).toBe(1);

  await page.keyboard.press("Escape");
  await expect.poll(() => dialog.count()).toBe(0);
  expect(await selectedTag()).toBe("h1");
}, 180_000);

test("Seconds takes 7,5 and 8s, and refuses words with a reason", async () => {
  await freshSample();
  await page.getByRole("button", { name: "Artboard" }).click();
  await page.getByRole("menuitem", { name: /^Video/u }).click();

  const seconds = page.locator('[data-panel] input[name="artboardLength"]');
  await expect.poll(() => seconds.count()).toBe(1);

  const duration = (): Promise<number | null> =>
    page.evaluate(
      () =>
        window.__studio.state().manifest.artboards.find((entry) => entry.name === "Video")
          ?.duration ?? null,
    );

  await expect.poll(duration).toBe(5000);

  await seconds.fill("7,5");
  await page.keyboard.press("Tab");
  await expect.poll(duration).toBe(7500);

  await seconds.fill("8s");
  await page.keyboard.press("Tab");
  await expect.poll(duration).toBe(8000);

  await seconds.fill("soon");
  await page.keyboard.press("Tab");
  await expect.poll(header).toContain("Seconds takes a number");
  expect(await duration()).toBe(8000);

  // The unit alone is not a length either.
  await seconds.fill("s");
  await page.keyboard.press("Tab");
  await expect.poll(header).toContain("Seconds takes a number");
  expect(await duration()).toBe(8000);
}, 180_000);

/** The tag of the row the layers tree names. */
const treeRow = (): Promise<string | null> =>
  page.evaluate(() => {
    const id = document
      .querySelector('[data-layers] [role="tree"]')
      ?.getAttribute("aria-activedescendant");

    const match =
      id === null || id === undefined || id === ""
        ? null
        : document.querySelector(`#${CSS.escape(id)}`);

    return match instanceof HTMLElement ? (match.dataset["row"] ?? null) : null;
  });

test("the layers tree is the only tab stop and arrows name the active row", async () => {
  await freshSample();

  const tabbables = (): Promise<readonly string[]> =>
    page.evaluate(() =>
      [...document.querySelectorAll("[data-layers] [tabindex]")].map(
        (entry) => `${entry.getAttribute("tabindex")}:${entry.getAttribute("role")}`,
      ),
    );

  await expect.poll(tabbables).toEqual(["0:tree"]);

  // Selected on the canvas, without touching the tree.
  const landingTarget = { artboard: "landing", file: "pages/landing.tsx", page };
  const heading = readLayers(await landing())[0]?.children[1]?.children[1];
  await click(landingTarget, heading);

  // Scroll the selection out of the layers list.
  await page.evaluate(() => {
    const layers = document.querySelector("[data-layers]");
    const inner = layers === null ? [] : [...layers.querySelectorAll("*")];

    const scrollable = inner.find(
      (entry): entry is HTMLElement =>
        entry instanceof HTMLElement && entry.scrollHeight > entry.clientHeight,
    );

    scrollable?.scrollTo({ top: scrollable?.scrollHeight ?? 0 });
  });
  await expect.poll(tabbables).toEqual(["0:tree"]);

  // The first arrow lands on the selection, the next ones move from there.
  await page.locator('[data-layers] [role="tree"]').focus();
  expect(await treeRow()).toBeNull();
  await page.keyboard.press("ArrowDown");
  await expect.poll(treeRow).toBe("h1");
  await page.keyboard.press("ArrowDown");
  await expect.poll(treeRow).toBe("p");
  await page.keyboard.press("End");

  const lastBoard = (): Promise<string | null> =>
    page.evaluate(() => window.__studio.state().manifest.artboards.at(-1)?.id ?? null);

  await expect.poll(treeRow).toBe(await lastBoard());
}, 180_000);

test("the page never threw", () => {
  expect(problems).toEqual([]);
});
