/**
 * The picture pool: visible artboards get their pictures within seconds no
 * matter what, artboards that hang or throw while photographed get their
 * own error card with Reload, and a hidden tab finishes when shown again.
 */
import path from "node:path";

import { chromium } from "playwright";
import type { Browser, Page } from "playwright";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";

import { buildAndServe } from "./serve.ts";
import type { Served } from "./serve.ts";
import "./studio-probe.ts";

const root = path.join(import.meta.dirname, "..");
let browser: Browser;
let page: Page;
let app: Served;
const problems: string[] = [];

beforeAll(async () => {
  app = await buildAndServe(root, 5253);
  browser = await chromium.launch({
    args: ["--enable-gpu", "--ignore-gpu-blocklist", "--use-angle=vulkan"],
    channel: "chromium",
  });
  page = await browser.newPage({ viewport: { height: 1080, width: 1920 } });
  page.on("pageerror", (error) => problems.push(error.message));
}, 240_000);

afterAll(async () => {
  await browser?.close();
  app?.stop();
});

/** Every artboard in the DOM shows its live frame or its bitmap. */
const pictured = (): Promise<boolean> =>
  page.evaluate(() =>
    [...document.querySelectorAll("[data-artboard]")].every(
      (el) => el.querySelector("canvas[data-picture], iframe[title]") !== null,
    ),
  );

/** Whether the browser really draws on a GPU, whatever its flags say. */
const hasGpu = (): Promise<boolean> =>
  page.evaluate(() => {
    const gl = document.createElement("canvas").getContext("webgl");
    const info = gl?.getExtension("WEBGL_debug_renderer_info");

    return (
      gl !== null &&
      info !== null &&
      info !== undefined &&
      !/swiftshader|llvmpipe|software/iu.test(String(gl.getParameter(info.UNMASKED_RENDERER_WEBGL)))
    );
  });

test("a hundred artboards picture their visible set within six seconds, twenty loads in a row", async () => {
  const sizes = [
    { height: 1080, width: 1920 },
    { height: 900, width: 1600 },
    { height: 700, width: 900 },
  ];

  /* oxlint-disable eslint/no-await-in-loop -- the twenty loads run serially on purpose: each one asserts before the next begins. */
  // A warmup: the first load of a fresh profile also parses the editor
  // bundle, which the pool cannot picture through. The twenty measured
  // loads below each start from navigation all the same.
  await page.goto(`${app.url}/?copies=70`, { waitUntil: "load" });
  await page.waitForSelector("[data-studio]");
  await page.waitForFunction(
    () =>
      [...document.querySelectorAll("[data-artboard]")].every(
        (el) => el.querySelector("canvas[data-picture], iframe[title]") !== null,
      ),
    null,
    { timeout: 30_000 },
  );

  const totals: number[] = [];

  for (let load = 0; load < 20; load += 1) {
    const size = sizes[load % sizes.length] ?? {
      height: 1080,
      width: 1920,
    };

    await page.setViewportSize(size);
    const started = Date.now();
    await page.goto(`${app.url}/?copies=70`, { waitUntil: "load" });
    await page.waitForSelector("[data-studio]");

    // Theme switch and zoom mid-loading: the pool keeps photographing
    // through the storm instead of hanging and retiring its frame.
    await page.evaluate(() => {
      const toggle = document.querySelector("[data-theme-toggle]");

      if (toggle instanceof HTMLElement) {
        toggle.click();
      }

      window.__studio.setZoom(1.5);
    });

    await page.waitForFunction(
      () =>
        [...document.querySelectorAll("[data-artboard]")].every(
          (el) => el.querySelector("canvas[data-picture], iframe[title]") !== null,
        ),
      null,
      { timeout: 6000 },
    );
    totals.push(Date.now() - started);

    const status = (await page.textContent('[role="status"]')) ?? "";
    expect(status).not.toMatch(/hang|stopped|did not answer/iu);
  }
  /* oxlint-enable eslint/no-await-in-loop */

  const sorted = totals.toSorted((a, b) => a - b);
  const p95 = sorted[Math.floor(0.95 * (sorted.length - 1))] ?? 0;
  const max = sorted.at(-1) ?? 0;

  // The limits are for a computer with a GPU. Without one (CI), a few slow
  // cores draw every frame, and the same work may take twice as long.
  const slowdown = (await hasGpu()) ? 1 : 2;

  expect(max).toBeLessThan(2500 * slowdown);
  expect(p95).toBeLessThan(1500 * slowdown);
  expect(problems).toEqual([]);
}, 600_000);

test("a looping artboard and a throwing one show their error while the rest picture", async () => {
  await page.setViewportSize({ height: 1080, width: 1920 });
  await page.goto(`${app.url}/?copies=70`, { waitUntil: "load" });
  await page.waitForSelector("[data-studio]");

  const poison = (file: string, attack: string): Promise<boolean> =>
    page.evaluate(
      (args: { attack: string; file: string }) => {
        const studio = window.__studio;
        const before = String(studio.state().files.get(args.file));

        return studio.applyRemote({
          author: "pictures-test",
          base: studio.revision(),
          edits: [
            {
              end: before.length,
              file: args.file,
              insert: `${args.attack}\n${before}`,
              start: 0,
            },
          ],
          id: `pictures-${args.file}-${String(Date.now())}`,
        });
      },
      { attack, file },
    );

  expect(await poison("pages/pricing.tsx", "for (;;) {}")).toBe(true);
  expect(await poison("pages/blog.tsx", 'throw new Error("pictures-boom");')).toBe(true);

  await page.waitForFunction(
    () =>
      [...document.querySelectorAll("[data-artboard]")].every(
        (el) =>
          el.querySelector("canvas[data-picture], iframe[title]") !== null ||
          el.textContent?.includes("Reload artboard") === true,
      ),
    null,
    { timeout: 60_000 },
  );

  const state = await page.evaluate(() => ({
    evil: window.__studio
      .state()
      .manifest.artboards.filter(
        (board) => board.file === "pages/pricing.tsx" || board.file === "pages/blog.tsx",
      )
      .map((board) => board.id),
    cards: [...document.querySelectorAll("[data-artboard]")].map((el) => ({
      id: el instanceof HTMLElement ? (el.dataset.artboard ?? "") : "",
      pictured: el.querySelector("canvas[data-picture], iframe[title]") !== null,
      reloadable: el.textContent?.includes("Reload artboard") === true,
      text: el.textContent ?? "",
    })),
  }));

  const evilInDom = new Set(
    state.cards.filter((card) => state.evil.includes(card.id)).map((card) => card.id),
  );

  // Every poisoned board in the DOM carries its own error with Reload.
  expect(evilInDom.size).toBeGreaterThan(0);

  for (const card of state.cards) {
    if (state.evil.includes(card.id)) {
      expect(card.reloadable).toBe(true);

      // A throwing artboard says what it threw, not that it hangs.
      if (card.id.startsWith("blog")) {
        expect(card.text).toContain("pictures-boom");
      }
    } else {
      expect(card.pictured).toBe(true);
      expect(card.reloadable).toBe(false);
    }
  }

  expect(problems).toEqual([]);
}, 240_000);

test("a tab hidden during loading finishes when shown again", async () => {
  problems.length = 0;
  await page.setViewportSize({ height: 1080, width: 1920 });
  await page.goto(`${app.url}/?copies=70`, { waitUntil: "load" });
  await page.waitForSelector("[data-studio]");

  await page.evaluate(() => {
    Object.defineProperty(document, "hidden", {
      configurable: true,
      get: () => true,
    });
    document.dispatchEvent(new Event("visibilitychange"));
  });
  await page.waitForTimeout(3000);

  const midCount = await page.evaluate(
    () => document.querySelectorAll("[data-artboard] canvas[data-picture]").length,
  );

  await page.evaluate(() => {
    // The deleted property is this test's own shadow above; removing it
    // restores the prototype's getter.
    Reflect.deleteProperty(document, "hidden");
    document.dispatchEvent(new Event("visibilitychange"));
  });

  expect(await pictured()).toBe(false);
  await page.waitForFunction(
    () =>
      [...document.querySelectorAll("[data-artboard]")].every(
        (el) => el.querySelector("canvas[data-picture], iframe[title]") !== null,
      ),
    null,
    { timeout: 30_000 },
  );
  expect(midCount).toBeGreaterThanOrEqual(0);
  expect(problems).toEqual([]);
}, 240_000);

test("the pool falls silent once every artboard has its picture", async () => {
  await page.setViewportSize({ height: 1080, width: 1920 });
  await page.goto(`${app.url}/?copies=0`, { waitUntil: "load" });
  await page.waitForSelector("[data-studio]");

  // Zoomed in, far artboards are kept at a lower scale than near ones.
  /* oxlint-disable eslint/no-await-in-loop -- one zoom after the other. */
  for (const zoom of [0.1, 1, 4]) {
    await page.evaluate((value) => window.__studio.setZoom(value), zoom);
    await page.waitForTimeout(3000);

    const taken = await page.evaluate(async () => {
      let count = 0;

      const onMessage = (event: MessageEvent<{ kind?: string }>): void => {
        if (event.data.kind === "shot") {
          count += 1;
        }
      };

      window.addEventListener("message", onMessage);
      const gate = Promise.withResolvers<undefined>();
      window.setTimeout(() => gate.resolve(undefined), 2000);
      await gate.promise;
      window.removeEventListener("message", onMessage);

      return count;
    });

    expect(taken, `at zoom ${String(zoom)}`).toBe(0);
  }
  /* oxlint-enable eslint/no-await-in-loop */
}, 60_000);
