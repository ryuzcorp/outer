/**
 * The timeline with a real mouse and keyboard over the built sample: a drag
 * rewrites the source and the picture, undo gives the bytes back, sequences
 * and pages play, presets come and go, and neither an outside edit nor a
 * spinning artboard gets in the way.
 */
import path from "node:path";

import { chromium } from "playwright";
import type { Browser, Frame, Locator, Page } from "playwright";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";

import { hasGpu } from "./gpu.ts";
import { buildAndServe } from "./serve.ts";
import type { Served } from "./serve.ts";
import "./studio-probe.ts";

const root = path.join(import.meta.dirname, "..");
let browser: Browser;
let page: Page;
let app: Served;
const problems: string[] = [];

beforeAll(async () => {
  app = await buildAndServe(root, 5250);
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

const source = (file: string): Promise<string> =>
  page.evaluate((name) => String(window.__studio.state().files.get(name)), file);

/** A fresh sample with `id` selected, its frame live and painted. */
const open = async (id: string): Promise<void> => {
  await page.goto(`${app.url}/sample`, { waitUntil: "load" });
  await page.waitForFunction(() => window.__studio?.hosts.size > 0, null, { timeout: 60_000 });
  await page.evaluate((board) => {
    window.__studio.setZoom(0.3);
    window.__studio.center(board);
  }, id);
  await painted(id);
};

const painted = async (id: string): Promise<void> => {
  await page.waitForFunction((board) => window.__studio.hosts.has(board), id);
  await page.evaluate(async (board) => {
    await window.__studio.hosts.get(board)?.lastPainted;
  }, id);
};

const artboard = (id: string): Locator => page.locator(`[data-artboard="${id}"] iframe[title]`);

const picture = (id: string): Promise<Buffer> => artboard(id).screenshot();

/** Waits until the artboard looks unlike `before`. */
const changes = async (id: string, before: Buffer): Promise<void> => {
  await expect.poll(async () => before.equals(await picture(id)), { timeout: 15_000 }).toBe(false);
};

const timeline = (): Locator => page.getByRole("region", { name: "Timeline" });

const bar = (row: string): Locator => page.locator(`[data-row="${row}"] [data-bar]`);

const boxOf = async (locator: Locator): Promise<{ x: number; y: number; width: number }> => {
  const box = await locator.boundingBox();

  if (!box) {
    throw new Error("not on screen");
  }

  return { width: box.width, x: box.x, y: box.y + box.height / 2 };
};

const widthOf = async (locator: Locator): Promise<number> => {
  const { width } = await boxOf(locator);

  return width;
};

const leftOf = async (locator: Locator): Promise<number> => {
  const { x } = await boxOf(locator);

  return x;
};

/**
 * Where an element of a live artboard sits on screen. The canvas scales the
 * frame, which Playwright's own boxes do not account for.
 */
const onScreen = async (id: string, selector: string): Promise<{ x: number; y: number }> => {
  const box = await artboard(id).boundingBox();
  const handle = await artboard(id).elementHandle();
  const frame = await handle?.contentFrame();

  if (!box || !frame) {
    throw new Error("no live frame");
  }

  const at = await frame.locator(selector).evaluate((element) => {
    const rect = element.getBoundingClientRect();

    return { width: window.innerWidth, x: rect.x + 20, y: rect.y + rect.height / 2 };
  });

  const scale = box.width / at.width;

  return { x: box.x + at.x * scale, y: box.y + at.y * scale };
};

/** The playhead in ms, as the ruler says it. */
const playhead = async (): Promise<number> =>
  Number(await page.getByRole("slider", { name: "Playhead" }).getAttribute("aria-valuenow"));

const startOfTitle = async (): Promise<number> => {
  const found = /<Clip start=\{(?<at>\d+)\}>\s*<p/u.exec(await source("motion/hero.tsx"));

  return Number(found?.groups?.["at"]);
};

/** Click the ruler at `ms`, on the clock of the bar `row` that starts at `at`. */
const scrubTo = async (ms: number): Promise<void> => {
  const ruler = page.getByRole("slider", { name: "Playhead" });
  const box = await boxOf(ruler);
  const zero = await boxOf(bar("motion/hero.tsx#Clip#0"));
  // The first clip starts at 0 and lasts 2.5 s: that gives the scale.
  await page.mouse.click(zero.x + (ms / 2500) * zero.width, box.y);
};

test("dragging a clip previews, writes one edit and undo gives the bytes back", async () => {
  await open("seq-hero");
  const before = await source("motion/hero.tsx");
  await scrubTo(1500);
  await expect.poll(playhead).toBeGreaterThan(1400);
  const shown = await picture("seq-hero");

  const title = await boxOf(bar("motion/hero.tsx#Clip#1"));
  await page.mouse.move(title.x + 8, title.y);
  await page.mouse.down();
  const scale = (await widthOf(bar("motion/hero.tsx#Clip#0"))) / 2500;
  await page.mouse.move(title.x + 8 + 1500 * scale, title.y, { steps: 8 });

  // The title now starts after the playhead: gone from the frame, while the
  // source still says what it said.
  await changes("seq-hero", shown);
  expect(await source("motion/hero.tsx")).toBe(before);

  await page.mouse.up();
  await expect.poll(startOfTitle).toBeGreaterThan(2500);
  await painted("seq-hero");
  await changes("seq-hero", shown);

  await page.getByRole("button", { name: "Undo" }).click();
  expect(await source("motion/hero.tsx")).toBe(before);
  await expect.poll(() => page.evaluate(() => window.__studio.state().undoable)).toBe(false);
  expect(problems).toEqual([]);
}, 180_000);

test("the right edge changes the duration and Escape gives the drag up", async () => {
  await open("seq-hero");
  const before = await source("motion/hero.tsx");
  const clip = bar("motion/hero.tsx#Clip#0");
  const box = await boxOf(clip);
  const edge = box.x + box.width - 2;

  await page.mouse.move(edge, box.y);
  await page.mouse.down();
  await page.mouse.move(edge + 60, box.y, { steps: 4 });
  await page.keyboard.press("Escape");
  await page.mouse.up();
  expect(await source("motion/hero.tsx")).toBe(before);

  await page.mouse.move(edge, box.y);
  await page.mouse.down();
  await page.mouse.move(edge + 60, box.y, { steps: 4 });
  await page.mouse.up();
  await expect.poll(() => source("motion/hero.tsx")).not.toContain("duration={2500}");
  expect(await source("motion/hero.tsx")).toMatch(/<Clip start=\{0\} duration=\{\d{4}\}>/u);
}, 180_000);

/** p95 of the time between frames over two seconds, inside `target`. */
const frameTimes = (target: Frame | Page): Promise<number> =>
  target.evaluate(async () => {
    const times: number[] = [];
    const done = Promise.withResolvers<undefined>();
    const started = performance.now();
    let last = started;

    const tick = (now: number): void => {
      times.push(now - last);
      last = now;

      if (now - started < 2000) {
        requestAnimationFrame(tick);
      } else {
        done.resolve(undefined);
      }
    };

    requestAnimationFrame(tick);
    await done.promise;
    times.sort((a, b) => a - b);

    return times[Math.floor(times.length * 0.95)] ?? 0;
  });

test("a sequence plays in the frame, smoothly, and the keys drive the playhead", async () => {
  await open("seq-hero");
  const still = await picture("seq-hero");
  // The keys are the timeline's while the focus is in it.
  await timeline().focus();

  await page.keyboard.press("Space");
  await changes("seq-hero", still);
  await expect.poll(playhead).toBeGreaterThan(500);

  const handle = await artboard("seq-hero").elementHandle();
  const frame = await handle?.contentFrame();

  if (!frame) {
    throw new Error("no frame");
  }

  const [editor, inside] = await Promise.all([frameTimes(page), frameTimes(frame)]);
  console.log(
    `playing, p95 frame time: editor ${editor.toFixed(1)} ms, frame ${inside.toFixed(1)} ms`,
  );
  // 60 fps is the aim on a GPU; software rendering (CI) only proves it moves.
  const limit = (await hasGpu(page)) ? 34 : 200;
  expect(editor).toBeLessThan(limit);
  expect(inside).toBeLessThan(limit);

  await page.keyboard.press("Space");
  const paused = await playhead();
  await page.waitForTimeout(300);
  expect(await playhead()).toBe(paused);

  await page.keyboard.press("Home");
  expect(await playhead()).toBe(0);
  await page.keyboard.press("ArrowRight");
  await page.keyboard.press("ArrowRight");
  expect(await playhead()).toBe(67);
  await page.keyboard.press("ArrowLeft");
  expect(await playhead()).toBe(33);
  await page.keyboard.press("End");
  const end = await playhead();
  expect(end).toBeGreaterThan(2000);

  // Without the loop it stops at the end; from there Play starts over.
  await page.getByRole("switch", { name: "Loop" }).click();
  await page.keyboard.press("Home");

  for (let i = 0; i < 4; i += 1) {
    // oxlint-disable-next-line eslint/no-await-in-loop -- one key after another.
    await page.keyboard.press("ArrowLeft");
  }

  await timeline().getByRole("button", { name: "Play" }).click();
  await expect.poll(playhead, { timeout: end + 5000 }).toBe(end);
  await expect.poll(() => timeline().getByRole("button", { name: "Play" }).count()).toBe(1);
  await page.getByRole("switch", { name: "Loop" }).click();
}, 180_000);

test("a sequence's length is set in the timeline and undone like any edit", async () => {
  await open("seq-hero");
  const readout = page.locator("[data-readout]");
  await timeline().getByLabel("Length (s)").fill("8");
  await timeline().getByLabel("Length (s)").press("Enter");
  await expect.poll(() => readout.textContent()).toContain("/ 8.00 s");
  await page.keyboard.press("Tab");

  await page.getByRole("button", { name: "Undo" }).click();
  await expect.poll(() => readout.textContent()).toContain("/ 6.00 s");
  expect(problems).toEqual([]);
}, 180_000);

test("fields and easing edit the picked bar, and a locked one says why", async () => {
  await open("seq-hero");
  await bar("motion/hero.tsx#styles.line").click();
  const fields = timeline().getByRole("region", { name: "Selected bar" });

  await fields.getByLabel("Delay (s)").fill("0.4");
  await fields.getByLabel("Delay (s)").press("Enter");
  await expect.poll(() => source("motion/hero.tsx")).toContain('animationDelay: "400ms"');

  await fields.getByLabel("Easing").selectOption("ease-out");
  await expect
    .poll(() => source("motion/hero.tsx"))
    .toContain('animationTimingFunction: "ease-out"');

  await fields.getByLabel("Easing").selectOption("custom");
  await fields.getByLabel("x1").fill("0.3");
  await fields.getByLabel("x1").press("Enter");
  await expect
    .poll(() => source("motion/hero.tsx"))
    .toContain('animationTimingFunction: "cubic-bezier(0.3, 0, 0.58, 1)"');

  // Each change is its own step: undo takes back only the last one.
  await page.getByRole("button", { name: "Undo" }).click();
  expect(await source("motion/hero.tsx")).toContain("cubic-bezier(0, 0, 0.58, 1)");

  await open("seq-countdown");
  await timeline().locator("[data-bar]").first().click();
  expect(await fields.textContent()).toContain("Change this in the code:");
  expect(await fields.getByRole("spinbutton").count()).toBe(0);
  expect(problems).toEqual([]);
}, 180_000);

test("Ctrl and the wheel zoom the ruler, Shift and the wheel scroll it", async () => {
  await open("seq-hero");
  const clip = bar("motion/hero.tsx#Clip#0");
  const before = await boxOf(clip);

  await page.mouse.move(before.x + 40, before.y);
  await page.keyboard.down("Control");
  await page.mouse.wheel(0, -600);
  await page.keyboard.up("Control");
  await expect.poll(() => widthOf(clip)).toBeGreaterThan(before.width * 3);

  const zoomed = await boxOf(clip);
  await page.keyboard.down("Shift");
  await page.mouse.wheel(0, 300);
  await page.keyboard.up("Shift");
  await expect.poll(() => leftOf(clip)).toBeLessThan(zoomed.x - 200);

  await timeline().getByRole("button", { name: "Fit" }).click();
  await expect.poll(() => widthOf(clip)).toBeCloseTo(before.width, 0);
}, 180_000);

test("a preset animates the clicked element, a page plays it once, and it can be removed", async () => {
  await open("landing");
  const before = await source("pages/landing.tsx");
  await expect
    .poll(() => timeline().textContent())
    .toContain("Nothing on this artboard moves yet.");

  const heading = await onScreen("landing", "h1");
  await page.mouse.click(heading.x, heading.y);
  await expect
    .poll(() => page.evaluate(() => window.__studio.selected().element !== null))
    .toBe(true);

  await timeline().getByRole("button", { name: "Animate" }).click();
  expect(await timeline().textContent()).toContain("Animate Shipping software across the fjords");
  await timeline().getByRole("button", { exact: true, name: "Fade" }).click();
  await expect.poll(() => source("pages/landing.tsx")).toContain("animationName");

  // A page rests at the end of its entrance, so the heading stays visible.
  await expect.poll(playhead).toBeGreaterThan(0);
  const rest = await playhead();
  await painted("landing");
  const resting = await picture("landing");

  await timeline().getByRole("button", { name: "Play" }).click();
  await expect.poll(playhead).toBeLessThan(rest);
  await expect.poll(playhead, { timeout: rest + 5000 }).toBe(rest);
  await expect.poll(() => timeline().getByRole("button", { name: "Play" }).count()).toBe(1);
  await page.keyboard.press("Home");
  await changes("landing", resting);

  await timeline().getByRole("button", { name: "Remove animation" }).click();
  await expect.poll(() => source("pages/landing.tsx")).not.toContain("animationName");
  await expect
    .poll(() => timeline().textContent())
    .toContain("Nothing on this artboard moves yet.");

  await page.getByRole("button", { name: "Undo" }).click();
  await page.getByRole("button", { name: "Undo" }).click();
  expect(await source("pages/landing.tsx")).toBe(before);
  expect(problems).toEqual([]);
}, 180_000);

test("an outside edit during a drag survives the release", async () => {
  await open("seq-hero");
  const title = await boxOf(bar("motion/hero.tsx#Clip#1"));

  await page.mouse.move(title.x + 8, title.y);
  await page.mouse.down();
  await page.mouse.move(title.x + 80, title.y, { steps: 4 });

  await page.evaluate(() => {
    const file = "motion/hero.tsx";
    const text = String(window.__studio.state().files.get(file));
    const start = text.indexOf("Good morning, coast");
    window.__studio.agent([{ end: start + "Good morning".length, file, insert: "Ahoy", start }]);
  });

  await page.mouse.move(title.x + 120, title.y, { steps: 4 });
  await page.mouse.up();

  await expect.poll(startOfTitle).toBeGreaterThan(1200);
  expect(await source("motion/hero.tsx")).toContain("Ahoy, coast");
}, 180_000);

/** Someone else adds a clip above the two in the hero sequence. */
const insertClip = (): Promise<void> =>
  page.evaluate(() => {
    const file = "motion/hero.tsx";
    const text = String(window.__studio.state().files.get(file));
    const start = text.indexOf("<Clip start={0}");
    window.__studio.agent([
      {
        end: start,
        file,
        insert: "<Clip start={100}>\n        <i>Theirs</i>\n      </Clip>\n      ",
        start,
      },
    ]);
  });

test("a clip inserted above mid-drag does not take the drag", async () => {
  await open("seq-hero");
  const title = await boxOf(bar("motion/hero.tsx#Clip#1"));

  await page.mouse.move(title.x + 8, title.y);
  await page.mouse.down();
  await page.mouse.move(title.x + 80, title.y, { steps: 4 });
  // The bar being dragged is now the third clip of the file.
  await insertClip();
  await page.mouse.move(title.x + 160, title.y, { steps: 4 });
  await page.mouse.up();

  await expect.poll(startOfTitle).toBeGreaterThan(1200);
  const after = await source("motion/hero.tsx");
  expect(after).toContain("<Clip start={100}>");
  expect(after).toContain("<Clip start={0} duration={2500}>");
  await expect.poll(() => bar("motion/hero.tsx#Clip#2").getAttribute("aria-pressed")).toBe("true");
}, 180_000);

test("a drag ends unwritten when its clip is retimed, a field when its clip is", async () => {
  await open("seq-hero");
  const title = await boxOf(bar("motion/hero.tsx#Clip#1"));

  const retime = (from: number, to: number): Promise<void> =>
    page.evaluate(
      ([before, after]) => {
        const file = "motion/hero.tsx";
        const text = String(window.__studio.state().files.get(file));
        const start = text.indexOf(before);
        window.__studio.agent([{ end: start + before.length, file, insert: after, start }]);
      },
      [`start={${String(from)}}`, `start={${String(to)}}`] as const,
    );

  await page.mouse.move(title.x + 8, title.y);
  await page.mouse.down();
  await page.mouse.move(title.x + 80, title.y, { steps: 4 });
  await retime(1200, 900);
  await expect.poll(() => timeline().locator('[role="status"]').textContent()).toContain("changed");
  await page.mouse.move(title.x + 160, title.y, { steps: 4 });
  await page.mouse.up();
  expect(await startOfTitle()).toBe(900);

  const delay = timeline().getByRole("region", { name: "Selected bar" }).getByLabel("Delay (s)");
  await delay.fill("2");
  await retime(900, 700);
  await delay.press("Enter");
  await expect.poll(() => timeline().locator('[role="status"]').textContent()).toContain("changed");
  expect(await startOfTitle()).toBe(700);
  // The refused field shows what the document says again.
  await expect.poll(() => delay.inputValue()).toBe("0.7");

  // Untouched by them, the same field writes to its clip wherever it now sits.
  await delay.blur();
  await delay.fill("2");
  await insertClip();
  await delay.press("Enter");
  await expect.poll(startOfTitle).toBe(2000);
  expect(await source("motion/hero.tsx")).toContain("<Clip start={100}>");
  expect(problems).toEqual([]);
}, 180_000);

test("an artboard stuck in a loop does not freeze the timeline", async () => {
  await open("seq-hero");

  await page.evaluate(() => {
    const file = "motion/hero.tsx";
    const text = String(window.__studio.state().files.get(file));
    const start = text.indexOf("return (", text.indexOf("function SeqHero"));
    window.__studio.agent([{ end: start, file, insert: "for (;;) {}\n  ", start }]);
  });

  const started = Date.now();
  await timeline().getByRole("button", { name: "Play" }).click();
  await expect.poll(playhead).toBeGreaterThan(200);
  await page.keyboard.press("Space");
  await page.keyboard.press("Home");
  expect(await playhead()).toBe(0);
  await timeline().getByRole("button", { name: "Hide the timeline" }).click();
  await timeline().getByRole("button", { name: "Show the timeline" }).click();
  expect(Date.now() - started).toBeLessThan(10_000);
}, 180_000);

test("the timeline remembers its shape and stays off small screens", async () => {
  await open("seq-hero");
  const handle = page.getByRole("separator", { name: "Timeline height" });
  await handle.focus();
  await handle.press("ArrowUp");
  const before = await timeline().boundingBox();
  await timeline().getByRole("button", { name: "Hide the timeline" }).click();

  await open("seq-hero");
  await timeline().getByRole("button", { name: "Show the timeline" }).click();
  const after = await timeline().boundingBox();
  expect(after?.height).toBe(before?.height);

  await page.setViewportSize({ height: 800, width: 600 });
  await expect.poll(() => timeline().count()).toBe(0);
  await page.setViewportSize({ height: 900, width: 1600 });
}, 180_000);

const isValid = (locator: Locator): Promise<boolean> =>
  locator.evaluate((el) => el instanceof HTMLInputElement && el.validity.valid);

test("timeline number fields stay valid for accepted values and arrow keys step by 0.1 s or 1 s with Shift", async () => {
  await open("seq-hero");
  const length = timeline().getByLabel("Length (s)");

  await length.fill("2");
  await length.press("Enter");
  expect(await isValid(length)).toBe(true);

  await length.fill("5");
  await length.press("Enter");
  expect(await isValid(length)).toBe(true);

  await length.fill("0.6");
  await length.press("Enter");
  await length.press("ArrowUp");
  await expect.poll(() => length.inputValue()).toBe("0.7");
  expect(await isValid(length)).toBe(true);

  await length.press("Shift+ArrowUp");
  await expect.poll(() => length.inputValue()).toBe("1.7");
  expect(await isValid(length)).toBe(true);

  await length.press("Shift+ArrowDown");
  await expect.poll(() => length.inputValue()).toBe("0.7");

  await bar("motion/hero.tsx#styles.line").click();
  const fields = timeline().getByRole("region", { name: "Selected bar" });
  const duration = fields.getByLabel("Duration (s)");
  const delay = fields.getByLabel("Delay (s)");

  await duration.fill("1");
  await duration.press("Enter");
  expect(await isValid(duration)).toBe(true);

  await duration.press("ArrowUp");
  await expect.poll(() => duration.inputValue()).toBe("1.1");
  await duration.press("Shift+ArrowUp");
  await expect.poll(() => duration.inputValue()).toBe("2.1");
  expect(await isValid(duration)).toBe(true);

  await delay.fill("0.25");
  await delay.press("Enter");
  expect(await isValid(delay)).toBe(true);
  await delay.press("ArrowUp");
  await expect.poll(() => delay.inputValue()).toBe("0.35");
  await delay.press("Shift+ArrowUp");
  await expect.poll(() => delay.inputValue()).toBe("1.35");
  expect(await isValid(delay)).toBe(true);
  expect(problems).toEqual([]);
}, 180_000);
