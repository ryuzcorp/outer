import { writeFileSync } from "node:fs";
import path from "node:path";

import { chromium } from "playwright";
import type { Browser, Page } from "playwright";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";

import { buildAndServe } from "./serve.ts";
import type { Served } from "./serve.ts";
import "./studio-probe.ts";

declare global {
  interface Window {
    /** Scratch slot where the pixel test stashes the bitmap it compares. */
    __cmp?: ImageBitmap;
  }
}

const tokenOf = (): string => window.__studio.hosts.get("landing")?.token ?? "missing";

const root = path.join(import.meta.dirname, "..");
let browser: Browser;
let page: Page;
let app: Served;
const problems: string[] = [];

beforeAll(async () => {
  app = await buildAndServe(root, 5251);
  browser = await chromium.launch();
  page = await browser.newPage({ viewport: { height: 1080, width: 1920 } });
  page.on("pageerror", (error) => problems.push(error.message));
  await page.goto(`${app.url}/sample`, { waitUntil: "networkidle" });
  await page.waitForSelector("[data-studio]");
  await page.waitForFunction(
    () => window.__studio && [...window.__studio.hosts.keys()].length > 0,
    null,
    {
      timeout: 120_000,
    },
  );
}, 240_000);

afterAll(async () => {
  await browser?.close();
  app?.stop();
});

test("loading the sample is not an edit: nothing promotes, reloads or undoes", async () => {
  // The initial import is loading, not an edit: the first full state sets
  // the state once. Regression cover: the seed used to arrive as a remote
  // update, promoting the first boards into the live budget (landing,
  // pricing and blog all mounted) and bumping the revision.
  await page.goto(`${app.url}/sample?copies=0`, { waitUntil: "load" });
  await page.waitForSelector("[data-studio]");
  await page.waitForFunction(
    () => window.__studio && [...window.__studio.hosts.keys()].length > 0,
    null,
    {
      timeout: 120_000,
    },
  );

  // Settle past any late mount: a promoted board would be live by now.
  await page.waitForTimeout(3000);

  const boot = await page.evaluate(() => ({
    pricingLive: document.querySelector('[data-artboard="pricing"] iframe[title]') !== null,
    revision: window.__studio.revision(),
    selected: window.__studio.selected().id,
    undoable: window.__studio.state().undoable,
    agentUndoable: window.__studio.state().agentUndoable,
  }));

  expect(boot.pricingLive).toBe(false);
  expect(boot.revision).toBe(0);
  expect(boot.selected).toBe("landing");
  expect(boot.undoable).toBe(false);
  expect(boot.agentUndoable).toBe(false);
}, 120_000);

test("thirty artboards share one canvas, with only the used ones live", async () => {
  await page.waitForFunction(
    () => document.querySelectorAll("[data-artboard] canvas[data-picture]").length >= 25,
    null,
    {
      timeout: 180_000,
    },
  );

  const counts = await page.evaluate(() => ({
    artboards: document.querySelectorAll("[data-artboard]").length,
    frames: document.querySelectorAll("[data-artboard] iframe[title]").length,
    shots: document.querySelectorAll("[data-artboard] canvas[data-picture]").length,
  }));

  expect(counts.artboards).toBe(30);
  expect(counts.frames).toBeLessThanOrEqual(4);
  expect(counts.shots).toBeGreaterThanOrEqual(25);
}, 180_000);

test("selecting through the budget retires idle frames to bitmaps", async () => {
  // The live budget is the selection plus two recent picks; walking five
  // artboards must retire the first ones to snapshots. Serial on purpose:
  // each step waits for its frame before the next select retires it.
  /* oxlint-disable eslint/no-await-in-loop -- serial selection is the point; each frame must boot before the next select. */
  for (const id of ["pricing", "seq-hero", "seq-deploy", "seq-cards", "seq-prices"]) {
    await page.evaluate((artboard) => window.__studio.select(artboard), id);
    await page.waitForFunction(
      (artboard) => [...window.__studio.hosts.keys()].includes(artboard),
      id,
      { timeout: 60_000 },
    );
  }
  /* oxlint-enable eslint/no-await-in-loop */

  await page.waitForFunction(
    () => document.querySelector('[data-artboard="landing"] canvas[data-picture]') !== null,
    null,
    { timeout: 90_000 },
  );

  const counts = await page.evaluate(() => ({
    frames: document.querySelectorAll("[data-artboard] iframe[title]").length,
    landingFrame: document.querySelector('[data-artboard="landing"] iframe[title]') !== null,
    landingShot: document.querySelector('[data-artboard="landing"] canvas[data-picture]') !== null,
    selectedFrame: document.querySelector('[data-artboard="seq-prices"] iframe[title]') !== null,
  }));

  expect(counts.selectedFrame).toBe(true);
  expect(counts.landingFrame).toBe(false);
  expect(counts.landingShot).toBe(true);
  expect(counts.frames).toBeLessThanOrEqual(4);

  await page.evaluate(() => window.__studio.select("landing"));
  await page.waitForFunction(() => [...window.__studio.hosts.keys()].includes("landing"), null, {
    timeout: 60_000,
  });
}, 240_000);

test("project code cannot reach the editor, and forged messages are ignored", async () => {
  // The sandbox attribute is the boundary: scripts run, same-origin does not.
  const sandbox = await page.evaluate(() => {
    const frame = document.querySelector('[data-artboard="landing"] iframe[title]');

    if (!(frame instanceof HTMLIFrameElement)) {
      return { error: "no frame" };
    }

    return { sandbox: frame.getAttribute("sandbox") };
  });

  expect(sandbox).toEqual({ sandbox: "allow-scripts" });

  // What project code sees from inside: no parent document, no storage,
  // no cookies, and a null origin.
  const verdict = await page
    .frameLocator('[data-artboard="landing"] iframe[title]')
    .locator("body")
    .evaluate(() => {
      const out: Record<string, string> = {};

      try {
        out.parent = String(window.parent.document);
      } catch {
        out.parent = "blocked";
      }

      try {
        window.localStorage.setItem("areia-probe", "1");
        out.storage = "writable";
      } catch {
        out.storage = "blocked";
      }

      try {
        out.cookie = document.cookie === "" ? "empty" : "readable";
      } catch {
        out.cookie = "blocked";
      }

      out.origin = window.origin;

      return out;
    });

  expect(verdict.parent).toBe("blocked");
  expect(verdict.storage).toBe("blocked");
  expect(verdict.cookie).toBe("blocked");
  expect(verdict.origin).toBe("null");

  // Forged messages with a wrong token change nothing: the frame still
  // answers its real host afterwards, with the same host token.
  const tokenBefore = await page.evaluate(tokenOf);
  await page.evaluate(() => {
    const live = document.querySelector('[data-artboard="landing"] iframe[title]');

    if (live instanceof HTMLIFrameElement) {
      live.contentWindow?.postMessage({ kind: "seek", ms: 9999, token: "forged" }, "*");
      live.contentWindow?.postMessage({ kind: "load", token: "forged" }, "*");
      live.contentWindow?.postMessage("garbage", "*");
    }
  });
  // One hit-test has a five-second fuse and a frame that just mounted (or
  // just reloaded after tripping its two-second load deadline under backlog)
  // can burn it; picking again rides out the jank.
  await expect
    .poll(
      async () => {
        await page.evaluate(() => window.__studio.pick("landing", 720, 270));

        return page.evaluate(() => window.__studio.selected().element !== null);
      },
      { interval: 2000, timeout: 30_000 },
    )
    .toBe(true);
  const tokenAfter = await page.evaluate(tokenOf);

  expect(tokenAfter).toBe(tokenBefore);
  expect(tokenBefore).not.toBe("missing");
}, 120_000);

test("every idle bitmap matches its live render within tolerance", async () => {
  // A blank or stale bitmap fails here: each shot must look like the same
  // artboard rendered live, pixel for pixel within antialiasing tolerance.
  // CDP clips the composed page, so transforms and viewport never matter.
  const cdp = await page.context().newCDPSession(page);

  const ids = await page.evaluate(() =>
    window.__studio.state().manifest.artboards.map((entry) => entry.id),
  );

  // The startup selection is live and has no bitmap: push it out of the
  // live budget so every artboard below has a shot to compare against.
  // Serial on purpose: each step waits for its frame before moving on.
  /* oxlint-disable eslint/no-await-in-loop -- serial selection is the point; screenshots must run one live frame at a time. */
  for (const id of ["pricing", "seq-hero", "seq-deploy"]) {
    await page.evaluate((artboard) => window.__studio.select(artboard), id);
    await page.waitForFunction(
      (artboard) => [...window.__studio.hosts.keys()].includes(artboard),
      id,
      { timeout: 60_000 },
    );
    await page.evaluate((artboard) => window.__studio.hosts.get(artboard)?.lastLoad, id);
  }

  await page.waitForFunction(
    () => document.querySelector('[data-artboard="landing"] canvas[data-picture]') !== null,
    null,
    { timeout: 120_000 },
  );

  const failures: {
    dead?: string | null;
    id: string;
    mean: number;
    p99: number;
    shotBlank: boolean | string;
  }[] = [];

  // Fit and full size in turn: a scaled-down bitmap must still be the whole
  // page, not the top-left corner. One zoom per leg, settled before its
  // loop so no refresh reshoots mid-comparison. Centering puts each card
  // at a known spot, so no scroll or measure can drift the clip.
  // Stash one board's bitmap on the page up front, copying it out of the
  // live map: the copy's bytes always match the scale read with it, even
  // while the 100% reshoot storm replaces and closes entries behind the
  // loop. A copy that races a close throws here and the caller retries
  // once; everything after compares owned bytes, never the live map.
  const stash = (artboard: string) =>
    page.evaluate(async (id) => {
      const shot = window.__studio.shots().get(id);

      const board = window.__studio.state().manifest.artboards.find((entry) => entry.id === id);

      if (!shot || !board) {
        return null;
      }

      try {
        window.__cmp = await createImageBitmap(shot.canvas);
      } catch {
        return { gone: true as const };
      }

      return {
        expected: {
          height: Math.round(board.height * shot.scale),
          width: Math.round(board.width * shot.scale),
        },
        gone: false as const,
        natural: { height: shot.canvas.height, width: shot.canvas.width },
      };
    }, artboard);

  // Serial per leg on purpose: each artboard goes live alone for its shot.
  /* oxlint-disable eslint/no-await-in-loop -- one zoom per leg, settled before its loop. */
  for (const leg of ["fit", "100"]) {
    await (leg === "fit"
      ? page.getByRole("button", { name: /^Fit/u }).click()
      : page.evaluate(() => window.__studio.setZoom(1)));

    // Every board has a picture before the loop starts.
    await page.waitForFunction(
      () =>
        window.__studio
          .state()
          .manifest.artboards.every(
            (board) => window.__studio.hosts.has(board.id) || window.__studio.shots().has(board.id),
          ),
      null,
      { timeout: 60_000 },
    );

    await page.waitForTimeout(1500);

    for (const id of ids) {
      if (leg === "100") {
        // Only boards near the view are kept sharp: go there and wait.
        await page.evaluate((artboard) => window.__studio.panTo(artboard), id);
        await page.waitForFunction(
          (artboard) =>
            window.__studio.hosts.has(artboard) ||
            (window.__studio.shots().get(artboard)?.scale ?? 0) >= 1,
          id,
          { timeout: 10_000 },
        );
      }

      let sized = await stash(id);

      if (!sized || sized.gone) {
        await page.waitForTimeout(1500);
        sized = await stash(id);
      }

      if (!sized || sized.gone) {
        // A board live since boot never needed a bitmap: its pixels are the
        // live frame itself, so there is no idle render to compare. Anything
        // else idle without a picture is a real gap.
        const live = await page.evaluate((artboard) => window.__studio.hosts.has(artboard), id);

        if (live) {
          continue;
        }

        failures.push({
          id: `${leg}:${id}`,
          mean: -1,
          p99: -1,
          shotBlank: "no-shot",
        });
        continue;
      }

      // The bitmap must be the artboard at the shooting scale: anything
      // smaller is a blurry stand-in, not an idle render.
      if (
        sized.natural.width !== sized.expected.width ||
        sized.natural.height !== sized.expected.height
      ) {
        failures.push({
          id: `${leg}:${id}`,
          mean: sized.natural.width,
          p99: sized.natural.height,
          shotBlank: `dims ${JSON.stringify(sized.expected)}`,
        });
        continue;
      }

      await page.evaluate((artboard) => window.__studio.center(artboard), id);
      await page.waitForFunction(
        (artboard) => [...window.__studio.hosts.keys()].includes(artboard),
        id,
        { timeout: 60_000 },
      );
      // The frame's own first-paint signal, not a timeout: capturing too
      // early reads the mounting iframe before it paints (white), while a
      // fixed wait either wastes time or still races a busy frame. The load
      // wait first rules out a host that has not booted its load yet.
      await page.evaluate((artboard) => window.__studio.hosts.get(artboard)?.lastLoad, id);
      await page.evaluate((artboard) => window.__studio.hosts.get(artboard)?.lastPainted, id);

      // Center() pans without scrolling, so the measured rect is stable
      // through the capture. Measuring also accounts for the card label
      // above the frame.
      const rect = await page.evaluate((artboard) => {
        const frame = document.querySelector(`[data-artboard="${artboard}"] iframe[title]`);

        if (!(frame instanceof HTMLIFrameElement)) {
          return null;
        }

        const box = frame.getBoundingClientRect();

        return { height: box.height, width: box.width, x: box.x, y: box.y };
      }, id);

      if (!rect) {
        failures.push({
          id: `${leg}:${id}`,
          mean: -1,
          p99: -1,
          shotBlank: "no-rect",
        });
        continue;
      }

      // At 100% a board can be larger than the canvas room: capture the
      // visible intersection (frame, viewport and room, so the side panel
      // and the transport bar never count as board pixels) and compare the
      // same fraction of the bitmap.
      const view = { height: 1080, width: 1920 };

      const room = await page.evaluate(() => {
        const canvas = document.querySelector("[data-canvas]");

        if (!(canvas instanceof HTMLElement)) {
          return null;
        }

        const box = canvas.getBoundingClientRect();
        // The insert bar floats over the canvas, so it is chrome too.
        const bar = document.querySelector("[data-insert]")?.getBoundingClientRect();

        return {
          height: (bar ? bar.top : box.bottom) - box.y,
          width: box.width,
          x: box.x,
          y: box.y,
        };
      });

      if (!room) {
        failures.push({
          id: `${leg}:${id}`,
          mean: -1,
          p99: -1,
          shotBlank: "no-rect",
        });
        continue;
      }

      const ix = Math.max(0, rect.x, room.x);
      const iy = Math.max(0, rect.y, room.y);

      const ix2 = Math.min(view.width, rect.x + rect.width, room.x + room.width);

      const iy2 = Math.min(view.height, rect.y + rect.height, room.y + room.height);

      // Inside by two pixels: fractional rects can round outward onto chrome.
      const clip = {
        height: iy2 - iy - 4,
        width: ix2 - ix - 4,
        x: ix + 2,
        y: iy + 2,
      };

      if (clip.width < 8 || clip.height < 8) {
        failures.push({
          id: `${leg}:${id}`,
          mean: -1,
          p99: -1,
          shotBlank: "no-rect",
        });
        continue;
      }

      const crop = {
        fh: clip.height / rect.height,
        fw: clip.width / rect.width,
        fx: (clip.x - rect.x) / rect.width,
        fy: (clip.y - rect.y) / rect.height,
      };

      // SAFETY: Page.captureScreenshot always answers PNG bytes as base64.
      const { data: live } = (await cdp.send("Page.captureScreenshot", {
        clip: { ...clip, scale: 1 },
        format: "png",
      })) as { data: string };

      const compared = await page.evaluate(
        async ({
          crop: fractions,
          png,
        }: {
          crop: { fh: number; fw: number; fx: number; fy: number };
          png: string;
        }) => {
          // Downscale both to the same small width: layout must match;
          // sharpness is asserted separately through the shot dimensions.
          // The bitmap is the one stashed up front, so no fetch can race
          // the reshoot storm here.
          // oxlint-disable-next-line unicorn/consistent-function-scoping
          const smallBitmap = (
            bitmap: ImageBitmap,
            part: { fh: number; fw: number; fx: number; fy: number } | null,
          ): ImageData => {
            if (bitmap.width === 0 || bitmap.height === 0) {
              throw new Error("empty image");
            }

            const sx = part ? part.fx * bitmap.width : 0;
            const sy = part ? part.fy * bitmap.height : 0;
            const sw = part ? part.fw * bitmap.width : bitmap.width;
            const sh = part ? part.fh * bitmap.height : bitmap.height;
            const scale = 240 / sw;

            const canvas = new OffscreenCanvas(240, Math.max(1, Math.round(sh * scale)));

            const context = canvas.getContext("2d");

            if (!context) {
              throw new Error("no 2d context");
            }

            context.drawImage(bitmap, sx, sy, sw, sh, 0, 0, 240, canvas.height);

            return context.getImageData(0, 0, 240, canvas.height);
          };

          const stashed = window.__cmp;

          if (!stashed) {
            throw new Error("no stashed bitmap");
          }

          const a = smallBitmap(stashed, fractions);

          const liveResponse = await fetch(png);

          const liveBitmap = await createImageBitmap(await liveResponse.blob());

          const b = smallBitmap(liveBitmap, null);

          // The bitmap must be painted, not a never-rendered transparency:
          // both sides could otherwise match as uniform blanks.
          let alpha = 0;

          for (let i = 3; i < a.data.length; i += 16) {
            alpha += a.data[i] ?? 0;
          }

          const alphaMean = alpha / Math.ceil(a.data.length / 16);

          // Clips round to whole CSS pixels; compare the shared region.
          const width = Math.min(a.width, b.width);
          const height = Math.min(a.height, b.height);
          const diffs: number[] = [];
          let sum = 0;
          let shotSum = 0;

          // Nearest-neighbour match: fractional canvas offsets shift glyph
          // edges by a pixel, which must not read as a content difference.
          for (let row = 0; row < height; row += 1) {
            for (let column = 0; column < width; column += 1) {
              const ai = (row * a.width + column) * 4;
              let best = 255;

              for (let oy = -1; oy <= 1; oy += 1) {
                const brow = Math.min(b.height - 1, Math.max(0, row + oy));

                for (let ox = -1; ox <= 1; ox += 1) {
                  const bcol = Math.min(b.width - 1, Math.max(0, column + ox));

                  const bi = (brow * b.width + bcol) * 4;

                  const d =
                    (Math.abs(a.data[ai] - b.data[bi]) +
                      Math.abs(a.data[ai + 1] - b.data[bi + 1]) +
                      Math.abs(a.data[ai + 2] - b.data[bi + 2])) /
                    3;

                  if (d < best) {
                    best = d;
                  }
                }
              }

              diffs.push(best);
              sum += best;
              shotSum += (a.data[ai] + a.data[ai + 1] + a.data[ai + 2]) / 3;
            }
          }

          const n = width * height;

          diffs.sort((x, y) => x - y);
          const mean = sum / n;
          const shotMean = shotSum / n;
          // A blank white shot has almost no variance; flag it directly.
          let variance = 0;

          for (let i = 0; i < n; i += 7) {
            const v = (a.data[i * 4] + a.data[i * 4 + 1] + a.data[i * 4 + 2]) / 3;

            variance += (v - shotMean) * (v - shotMean);
          }

          variance /= Math.floor(n / 7);

          // Resampling-calibrated: the live clip is a ~100 px GPU downscale,
          // so tiny text legitimately differs by single pixels (mobile scores
          // ~8). Blanks and wrong artboards score 40+. A near-identical pair
          // passes even when uniform (a true empty first frame, or a solid
          // fill under the 1% snapshot veil, which alone shifts every pixel by
          // up to ~3).
          const p99 = diffs[Math.floor(diffs.length * 0.99)] ?? 255;
          const identical = p99 <= 4;

          const match = alphaMean > 200 && (identical || (mean < 12 && variance > 1));

          return {
            alpha: Math.round(alphaMean),
            match,
            mean: Math.round(mean * 10) / 10,
            p99,
            shotBlank: !identical && variance <= 1,
          };
        },
        { crop, png: `data:image/png;base64,${live}` },
      );

      if (!compared.match) {
        failures.push({
          dead: await page.evaluate((artboard) => window.__studio.dead(artboard), id),
          id: `${leg}:${id}`,
          mean: compared.mean,
          p99: compared.p99,
          shotBlank: compared.shotBlank,
        });

        const shotDataUrl = await page.evaluate(() => {
          const stashed = window.__cmp;

          if (!stashed) {
            return null;
          }

          const canvas = document.createElement("canvas");
          canvas.width = stashed.width;
          canvas.height = stashed.height;
          canvas.getContext("2d")?.drawImage(stashed, 0, 0);

          return canvas.toDataURL("image/png");
        });

        writeFileSync(
          `/tmp/canvas-proof/fail-${leg}-${id}-shot.png`,
          Buffer.from(shotDataUrl?.split(",")[1] ?? "", "base64"),
        );
        writeFileSync(`/tmp/canvas-proof/fail-${leg}-${id}-live.png`, Buffer.from(live, "base64"));
      }
    }
  }

  await page.evaluate(() => {
    window.__cmp = undefined;
  });
  /* oxlint-enable eslint/no-await-in-loop */
  /* oxlint-enable eslint/no-await-in-loop -- one zoom per leg, settled before its loop. */

  expect(failures).toEqual([]);
}, 900_000);

test("an outside change lands on the live artboard without errors", async () => {
  const before = await page.evaluate(() => window.__studio.revision());

  const ok = await page.evaluate(() => {
    const state = window.__studio.state();
    const source = String(state.files.get("pages/landing.tsx"));
    const from = "Shipping software across the fjords";
    const start = source.indexOf(from);

    return window.__studio.agent([
      {
        end: start + from.length,
        file: "pages/landing.tsx",
        insert: "Shipping software across the outer fjords",
        start,
      },
    ]);
  });

  expect(ok).toBe(true);
  expect(await page.evaluate(() => window.__studio.revision())).toBe(before + 1);
}, 120_000);

test("the page never threw", () => {
  expect(problems).toEqual([]);
});
