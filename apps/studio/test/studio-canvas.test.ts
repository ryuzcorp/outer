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
  app = await buildAndServe(root, 5252);
  browser = await chromium.launch();
  page = await browser.newPage({ viewport: { height: 1080, width: 1920 } });
  page.on("pageerror", (error) => problems.push(error.message));
}, 240_000);

afterAll(async () => {
  await browser?.close();
  app?.stop();
});

const load = async (copies: number): Promise<void> => {
  await page.goto(`${app.url}/sample?copies=${copies}`, { waitUntil: "networkidle" });
  await page.waitForSelector("[data-studio]");
  await page.waitForFunction(
    () => window.__studio && [...window.__studio.hosts.keys()].length > 0,
    null,
    { timeout: 120_000 },
  );
};

test("thirty artboards show every picture in under five seconds", async () => {
  // A fully covered snapshot frame is throttled to ~1Hz and every picture
  // waits a second on its tick; the frame floats at 1% instead, and the
  // whole visible set lands in about a second. Five seconds is the generous
  // ceiling: a regression to per-picture compositor waits fails it loudly.
  const started = Date.now();
  await page.goto(`${app.url}/sample?copies=0`, { waitUntil: "load" });
  await page.waitForSelector("[data-studio]");
  await page.waitForFunction(
    () =>
      [...document.querySelectorAll("[data-artboard]")].every((el) =>
        el.querySelector("canvas[data-picture], iframe[title]"),
      ),
    null,
    { timeout: 30_000 },
  );

  expect(Date.now() - started).toBeLessThan(5000);
  expect(problems).toEqual([]);
});

const inDom = (id: string): Promise<boolean> =>
  page.evaluate((artboard) => document.querySelector(`[data-artboard="${artboard}"]`) !== null, id);

const liveFrame = (id: string): Promise<boolean> =>
  page.evaluate(
    (artboard) => document.querySelector(`[data-artboard="${artboard}"] iframe[title]`) !== null,
    id,
  );

test("a far artboard is not in the DOM and appears when panned to", async () => {
  await load(0);

  const ends = await page.evaluate(() => {
    const boards = window.__studio.state().manifest.artboards;
    const sorted = [...boards].toSorted((a, b) => a.x - b.x);

    return {
      far: sorted.at(-1)?.id ?? "",
      near: sorted[0]?.id ?? "",
    };
  });

  await page.evaluate(() => window.__studio.setZoom(1));
  await page.evaluate((id) => window.__studio.center(id), ends.near);
  await page.waitForTimeout(800);
  expect(await inDom(ends.far)).toBe(false);

  await page.evaluate((id) => window.__studio.center(id), ends.far);
  await page.waitForSelector(`[data-artboard="${ends.far}"]`);
  expect(await inDom(ends.far)).toBe(true);
  expect(await inDom(ends.near)).toBe(false);
}, 120_000);

test("a board moved to negative coordinates stays positioned", async () => {
  await load(0);
  await page.evaluate(() => window.__studio.center("landing"));
  await page.evaluate(() => window.__studio.move("landing", -800, -600));
  await page.waitForSelector('[data-artboard="landing"]');

  const pos = await page.evaluate(() => {
    // SAFETY: artboard cards render as divs; querySelector only widens the static type.
    const card = document.querySelector('[data-artboard="landing"]') as HTMLElement | null;

    return { left: card?.style.left ?? "", top: card?.style.top ?? "" };
  });

  expect(pos).toEqual({ left: "-800px", top: "-600px" });
}, 120_000);

test("a board larger than the viewport at 400% stays visible when selected", async () => {
  await load(0);
  await page.evaluate(() => window.__studio.center("seq-hero"));
  await page.evaluate(() => window.__studio.setZoom(4));
  await page.waitForTimeout(800);

  expect(await inDom("seq-hero")).toBe(true);
  expect(await liveFrame("seq-hero")).toBe(true);
}, 120_000);

test("overlapping artboards are both in the DOM", async () => {
  await load(0);
  await page.evaluate(() => {
    window.__studio.center("pricing");
    window.__studio.move("blog", 100, 100);
    window.__studio.move("pricing", 100, 100);
  });
  await page.waitForSelector('[data-artboard="blog"]');

  expect(await inDom("pricing")).toBe(true);
  expect(await inDom("blog")).toBe(true);
}, 120_000);

test("dragging across cells and beyond the old bounds keeps the board live", async () => {
  await load(0);

  const maxX = await page.evaluate(() =>
    Math.max(...window.__studio.state().manifest.artboards.map((entry) => entry.x)),
  );

  await page.evaluate((x) => {
    window.__studio.center("pricing");
    window.__studio.select("pricing");
    window.__studio.move("pricing", x + 5000, 2000);
  }, maxX);
  await page.waitForSelector('[data-artboard="pricing"]');

  const pos = await page.evaluate(() => {
    // SAFETY: artboard cards render as divs; querySelector only widens the static type.
    const card = document.querySelector('[data-artboard="pricing"]') as HTMLElement | null;

    return { left: card?.style.left ?? "", top: card?.style.top ?? "" };
  });

  expect(pos.left).toBe(`${String(maxX + 5000)}px`);
  expect(pos.top).toBe("2000px");

  // Beyond the old minimum: the grid origin moves without a visible jump.
  await page.evaluate(() => window.__studio.move("pricing", -3000, -1500));
  await page.waitForTimeout(500);

  const moved = await page.evaluate(() => {
    // SAFETY: artboard cards render as divs; querySelector only widens the static type.
    const card = document.querySelector('[data-artboard="pricing"]') as HTMLElement | null;

    return { left: card?.style.left ?? "", top: card?.style.top ?? "" };
  });

  expect(moved).toEqual({ left: "-3000px", top: "-1500px" });
}, 120_000);

test("the selected artboard off-screen keeps its live frame", async () => {
  await load(0);

  const ends = await page.evaluate(() => {
    const boards = window.__studio.state().manifest.artboards;
    const sorted = [...boards].toSorted((a, b) => a.x - b.x);

    return {
      far: sorted.at(-1)?.id ?? "",
      near: sorted[0]?.id ?? "",
    };
  });

  await page.evaluate((id) => window.__studio.center(id), ends.far);
  await page.evaluate((id) => window.__studio.select(id), ends.near);
  await page.waitForFunction((id) => [...window.__studio.hosts.keys()].includes(id), ends.near, {
    timeout: 60_000,
  });

  expect(await inDom(ends.near)).toBe(true);
  expect(await liveFrame(ends.near)).toBe(true);
}, 120_000);

test("Fit settles with 300 artboards", async () => {
  await load(270);

  const count = await page.evaluate(() => document.querySelectorAll("[data-artboard]").length);

  expect(count).toBeLessThanOrEqual(300);

  await page.getByRole("button", { name: /^Fit/u }).click();
  await page.waitForTimeout(2000);

  const boards = await page.evaluate(() => window.__studio.state().manifest.artboards.length);

  expect(boards).toBe(300);

  // A hundred artboards do not fit at the 10% interactive floor: Fit goes
  // as low as the content needs, and then every artboard is in the DOM.
  const label = (await page.getByRole("button", { name: /^Fit/u }).textContent()) ?? "";

  const percent = Number(/(?<zoom>\d+)/u.exec(label)?.groups?.["zoom"] ?? "100");

  expect(percent).toBeLessThan(10);

  const fitted = await page.evaluate(() => document.querySelectorAll("[data-artboard]").length);

  expect(fitted).toBe(300);
  expect(problems).toEqual([]);
}, 180_000);

test("a burst of outside edits lands on the live frame and the later picture", async () => {
  await load(0);

  // The pricing board idles as a bitmap until it is edited.
  expect(await liveFrame("pricing")).toBe(false);

  // Ten edits with no pause between them: each must still reach the frame,
  // and the last one must win, even when a load or a picture is in flight.
  let anchor = "Fjord";

  for (let round = 0; round < 10; round += 1) {
    const text = `Fjord ${round}.`;

    // eslint-disable-next-line no-await-in-loop -- sequential edits: each builds on the previous one's text.
    const ok = await page.evaluate(
      ({ from, insert }) => {
        const studio = window.__studio;
        const file = "pages/pricing.tsx";
        const start = String(studio.state().files.get(file)).indexOf(from);

        if (start === -1) {
          throw new Error("anchor gone");
        }

        return studio.agent([{ end: start + from.length, file, insert, start }]);
      },
      { from: anchor, insert: text },
    );

    expect(ok).toBe(true);
    anchor = text;
  }

  const revision = await page.evaluate(() => window.__studio.revision());

  // The edited board goes live so the pixels land in a frame, not in the
  // snapshot queue behind every other board.
  await page.waitForFunction(() => [...window.__studio.hosts.keys()].includes("pricing"), null, {
    timeout: 60_000,
  });

  const card = await page.$('[data-artboard="pricing"] iframe[title]');
  const frame = await card?.contentFrame();

  expect(frame).not.toBeNull();

  await frame?.waitForFunction((want) => document.body.textContent.includes(want), "Fjord 9.", {
    timeout: 60_000,
  });

  // Evict the board: the retiring photo must show the last version, not a
  // bitmap from before the burst. Center it first so the photo and any
  // reshoot run near the viewport instead of behind the far-board queue.
  await page.evaluate(() => window.__studio.center("pricing"));

  const others = await page.evaluate(() =>
    window.__studio
      .state()
      .manifest.artboards.map((board) => board.id)
      .filter((id) => id !== "landing" && id !== "pricing")
      .slice(0, 3),
  );

  for (const id of others) {
    // eslint-disable-next-line no-await-in-loop -- evictions apply in order; only the last one matters.
    await page.evaluate((board) => window.__studio.select(board), id);
  }

  await page.waitForFunction(() => ![...window.__studio.hosts.keys()].includes("pricing"), null, {
    timeout: 60_000,
  });
  await page.waitForFunction(
    (want) => window.__studio.shots().get("pricing")?.rev === want,
    revision,
    { timeout: 60_000 },
  );

  // One more edit while idle: the board goes live again and the frame shows
  // the new version.
  const idleOk = await page.evaluate((want) => {
    const studio = window.__studio;
    const file = "pages/pricing.tsx";
    const state = studio.state();
    const start = String(state.files.get(file)).indexOf("Fjord 9.");

    return studio.agent([{ end: start + "Fjord 9.".length, file, insert: want, start }]);
  }, "Fjord 10.");

  expect(idleOk).toBe(true);

  await page.waitForFunction(() => [...window.__studio.hosts.keys()].includes("pricing"), null, {
    timeout: 60_000,
  });

  const recard = await page.$('[data-artboard="pricing"] iframe[title]');
  const reframe = await recard?.contentFrame();

  expect(reframe).not.toBeNull();

  await reframe?.waitForFunction((want) => document.body.textContent.includes(want), "Fjord 10.", {
    timeout: 60_000,
  });
}, 180_000);

test("fifty fast edits while mounting converge on the last text with few loads", async () => {
  // One loop per frame: the first edits land while the frame is still
  // mounting (its first load has not answered), each newer edit only
  // replaces the wanted build, and the loop carries the newest one when
  // the in-flight load ends. The pixels end on the last text without a
  // load per edit.
  await load(0);
  await page.evaluate(() => window.__studio.setZoom(1));
  await page.evaluate((id) => window.__studio.center(id), "pricing");
  await page.evaluate((id) => window.__studio.select(id), "pricing");

  // One round trip: fifty edits back to back inside the page, so the whole
  // burst fits inside the mounting frame's first load. Newer edits only
  // replace the wanted build while a load is in flight; the loop carries
  // the newest one when it ends.
  const applied = await page.evaluate(() => {
    const studio = window.__studio;
    const file = "pages/pricing.tsx";
    let anchor = "Fjord";

    for (let round = 0; round < 50; round += 1) {
      const insert = `Fjord loop ${String(round)}.`;
      const start = String(studio.state().files.get(file)).indexOf(anchor);

      if (start === -1) {
        return round;
      }

      if (!studio.agent([{ end: start + anchor.length, file, insert, start }])) {
        return round;
      }

      anchor = insert;
    }

    return 50;
  });

  expect(applied).toBe(50);

  const card = await page.$('[data-artboard="pricing"] iframe[title]');
  const frame = await card?.contentFrame();

  expect(frame).not.toBeNull();

  await frame?.waitForFunction(
    (want) => document.body.textContent.includes(want),
    "Fjord loop 49.",
    {
      timeout: 60_000,
    },
  );

  const loads = await page.evaluate(() => window.__studio.hosts.get("pricing")?.loads ?? -1);

  expect(loads).toBeGreaterThan(0);
  expect(loads).toBeLessThanOrEqual(10);
}, 240_000);

test("an edit during a hanging load recovers on the repaired text", async () => {
  // A spinning module hangs its load (no answer before the deadline); an
  // edit that lands inside the hang replaces the wanted build, and the
  // loop carries the repair when the hung attempt ends instead of
  // retrying the spinning build into retirement.
  await load(0);
  await page.evaluate(() => window.__studio.setZoom(1));
  await page.evaluate((id) => window.__studio.center(id), "pricing");
  await page.evaluate((id) => window.__studio.select(id), "pricing");

  const spun = await page.evaluate(() => {
    const studio = window.__studio;
    const file = "pages/pricing.tsx";

    return studio.agent([{ end: 0, file, insert: "while (true) {}\n", start: 0 }]);
  });

  expect(spun).toBe(true);

  // The hanging load started (its request went out); repair inside its
  // deadline so the loop picks the repair up next.
  await page.waitForFunction(() => (window.__studio.hosts.get("pricing")?.loads ?? 0) > 0, null, {
    timeout: 60_000,
  });

  const fixed = await page.evaluate(() => {
    const studio = window.__studio;
    const file = "pages/pricing.tsx";
    const start = String(studio.state().files.get(file)).indexOf("while (true) {}\n");

    return studio.agent([{ end: start + "while (true) {}\n".length, file, insert: "", start }]);
  });

  expect(fixed).toBe(true);

  // The hung frame may have to go: whichever frame the card has by then.
  await page
    .frameLocator('[data-artboard="pricing"] iframe[title]')
    .getByText("Fjord")
    .first()
    .waitFor({ timeout: 60_000 });

  expect(await page.evaluate(() => window.__studio.dead("pricing"))).toBeNull();
}, 240_000);

test("edits around an eviction converge on the latest revision", async () => {
  // Evict the board, then edit while its reshoot is queued or in flight:
  // the in-flight picture carries an older revision, and each edit sets the
  // board's need again. The pump reshoots until the stored picture carries
  // exactly the latest revision: no path may drop that duty. (An edit also
  // re-prioritizes the board into the live budget, so the test evicts for
  // certain afterwards instead of assuming the eviction stuck.)
  await load(0);
  await page.evaluate(() => window.__studio.center("pricing"));
  await page.waitForFunction(() => [...window.__studio.hosts.keys()].includes("pricing"), null, {
    timeout: 60_000,
  });

  const others = await page.evaluate(() =>
    window.__studio
      .state()
      .manifest.artboards.map((board) => board.id)
      .filter((id) => id !== "landing" && id !== "pricing")
      .slice(0, 3),
  );

  for (const id of others) {
    // eslint-disable-next-line no-await-in-loop -- evictions apply in order; only the last one matters.
    await page.evaluate((board) => window.__studio.select(board), id);
  }

  let revision = 0;

  /* oxlint-disable eslint/no-await-in-loop -- the three edits race the eviction's reshoot on purpose; their order against the pump is the test. */
  for (let round = 0; round < 3; round += 1) {
    const text = `Fjord evict ${round}.`;

    // eslint-disable-next-line no-await-in-loop -- sequential edits: each builds on the previous one's text.
    const ok = await page.evaluate(
      ({ insert }) => {
        const studio = window.__studio;
        const file = "pages/pricing.tsx";
        const state = studio.state();
        const start = String(state.files.get(file)).indexOf("Fjord");

        if (start === -1) {
          throw new Error("anchor gone");
        }

        return studio.agent([{ end: start + 5, file, insert, start }]);
      },
      { insert: text },
    );

    expect(ok).toBe(true);
    revision = await page.evaluate(() => window.__studio.revision());
  }
  /* oxlint-enable eslint/no-await-in-loop */

  for (const id of others) {
    // eslint-disable-next-line no-await-in-loop -- evictions apply in order; only the last one matters.
    await page.evaluate((board) => window.__studio.select(board), id);
  }

  await page.waitForFunction(() => ![...window.__studio.hosts.keys()].includes("pricing"), null, {
    timeout: 60_000,
  });
  await page.waitForFunction(
    (want) => window.__studio.shots().get("pricing")?.rev === want,
    revision,
    { timeout: 60_000 },
  );
}, 180_000);

test("a burst of edits lands under CPU throttling", async () => {
  // The same staleness duty under a starved renderer: with the main thread
  // throttled fourfold, loads, paints and pongs all slow down, but every
  // picture still carries the revision it was taken at and the pump still
  // reshoots anything older until equal.
  await load(0);
  const cdp = await page.context().newCDPSession(page);

  try {
    await cdp.send("Emulation.setCPUThrottlingRate", { rate: 4 });
    await page.evaluate(() => window.__studio.center("pricing"));
    await page.waitForFunction(() => [...window.__studio.hosts.keys()].includes("pricing"), null, {
      timeout: 120_000,
    });

    let anchor = "Fjord";

    /* oxlint-disable eslint/no-await-in-loop -- sequential edits; the burst races in-flight pictures on purpose. */
    for (let round = 0; round < 5; round += 1) {
      const text = `Fjord slow ${round}.`;

      // eslint-disable-next-line no-await-in-loop -- sequential edits, racing pump.
      const ok = await page.evaluate(
        ({ from, insert }) => {
          const studio = window.__studio;
          const file = "pages/pricing.tsx";
          const start = String(studio.state().files.get(file)).indexOf(from);

          if (start === -1) {
            throw new Error("anchor gone");
          }

          return studio.agent([{ end: start + from.length, file, insert, start }]);
        },
        { from: anchor, insert: text },
      );

      expect(ok).toBe(true);
      anchor = text;
    }
    /* oxlint-enable eslint/no-await-in-loop */

    const revision = await page.evaluate(() => window.__studio.revision());

    const others = await page.evaluate(() =>
      window.__studio
        .state()
        .manifest.artboards.map((board) => board.id)
        .filter((id) => id !== "landing" && id !== "pricing")
        .slice(0, 3),
    );

    for (const id of others) {
      // eslint-disable-next-line no-await-in-loop -- evictions apply in order; only the last one matters.
      await page.evaluate((board) => window.__studio.select(board), id);
    }

    await page.waitForFunction(() => ![...window.__studio.hosts.keys()].includes("pricing"), null, {
      timeout: 120_000,
    });
    await page.waitForFunction(
      (want) => window.__studio.shots().get("pricing")?.rev === want,
      revision,
      { timeout: 120_000 },
    );
  } finally {
    await cdp.send("Emulation.setCPUThrottlingRate", { rate: 1 });
  }
}, 300_000);

test("the hidden snapshot frame never shows through the UI", async () => {
  /* oxlint-disable eslint/no-await-in-loop -- one settle per theme; the compares are the point. */
  for (const theme of ["light", "dark"]) {
    await page.goto(`${app.url}/sample?copies=0${theme === "dark" ? "&theme=dark" : ""}`, {
      waitUntil: "networkidle",
    });
    await page.waitForSelector("[data-studio]");
    await page.waitForFunction(
      () => window.__studio && [...window.__studio.hosts.keys()].length > 0,
      null,
      { timeout: 120_000 },
    );
    // Every artboard shows its frame or its bitmap: the shared frame has
    // photographed through the whole pump, so the hidden picture frame
    // above the UI is showing a real page at 1% opacity.
    await page.waitForFunction(
      () =>
        [...document.querySelectorAll("[data-artboard]")].every((el) =>
          el.querySelector("canvas[data-picture], iframe[title]"),
        ),
      null,
      { timeout: 300_000 },
    );
    await page.waitForTimeout(1000);

    const clip = await page.locator("header").boundingBox();

    if (!clip) {
      throw new Error("no header to compare");
    }

    // The hidden frame exists and has painted a page-sized picture.
    const hidden = await page.evaluate(() => {
      const frame = document.querySelector('body > iframe[aria-hidden="true"]');

      return frame instanceof HTMLIFrameElement
        ? { height: frame.offsetHeight, width: frame.offsetWidth }
        : null;
    });

    expect(hidden).not.toBeNull();
    expect(hidden?.width).toBeGreaterThan(300);

    const before = await page.screenshot({ clip });

    await page.evaluate(() => {
      document.querySelector('body > iframe[aria-hidden="true"]')?.remove();
    });
    await page.waitForTimeout(300);

    const after = await page.screenshot({ clip });

    // The frame floats above the app at 1% so the compositor keeps painting
    // it at 60fps (a fully covered frame is throttled to ~1Hz and every
    // picture would wait a second). The veil shifts no header pixel by
    // more than a few levels: invisible in either theme.
    const stats = await page.evaluate(
      async ({ a, b }: { a: string; b: string }) => {
        // oxlint-disable-next-line unicorn/consistent-function-scoping -- this whole closure runs in the browser: module scope here is Node, not the page.
        const decode = (url: string): Promise<ImageBitmap> =>
          fetch(url)
            .then((response) => response.blob())
            .then((blob) => createImageBitmap(blob));

        const prefix = "data:image/png;base64,";

        const [first, second] = await Promise.all([decode(prefix + a), decode(prefix + b)]);

        const canvas = document.createElement("canvas");
        canvas.width = first.width;
        canvas.height = first.height;
        const context = canvas.getContext("2d", { willReadFrequently: true });

        if (!context) {
          return { max: -1, mean: -1 };
        }

        context.drawImage(first, 0, 0);

        const firstData = context.getImageData(0, 0, canvas.width, canvas.height).data;

        context.clearRect(0, 0, canvas.width, canvas.height);
        context.drawImage(second, 0, 0);

        const secondData = context.getImageData(0, 0, canvas.width, canvas.height).data;

        let max = 0;
        let sum = 0;

        for (let index = 0; index < firstData.length; index += 1) {
          const diff = Math.abs((firstData[index] ?? 0) - (secondData[index] ?? 0));

          if (diff > max) {
            max = diff;
          }

          sum += diff;
        }

        first.close();
        second.close();

        return { max, mean: sum / firstData.length };
      },
      { a: before.toString("base64"), b: after.toString("base64") },
    );

    expect(stats.max).toBeLessThanOrEqual(4);
    expect(stats.mean).toBeLessThan(2);
  }
  /* oxlint-enable eslint/no-await-in-loop */
}, 600_000);

test("a shared component edit keeps off-screen artboards idle", async () => {
  await load(70);
  await page.evaluate(() => window.__studio.setZoom(1));
  await page.evaluate((id) => window.__studio.center(id), "pricing");
  await page.waitForFunction((id) => [...window.__studio.hosts.keys()].includes(id), "pricing", {
    timeout: 60_000,
  });
  // Every board in view shows its frame or its bitmap before the edit.
  await page.waitForFunction(
    () =>
      [...window.__studio.visible()].every(
        (id) => window.__studio.hosts.has(id) || window.__studio.shots().has(id),
      ),
    null,
    { timeout: 300_000 },
  );

  const seen = await page.evaluate(() => window.__studio.visible());

  expect(seen).toContain("pricing");
  expect(seen).not.toContain("features");

  const rev = await page.evaluate(() => window.__studio.revision());

  const ok = await page.evaluate(() => {
    const studio = window.__studio;
    const file = "ui.tsx";
    const source = String(studio.state().files.get(file));
    const from = "Northwind";
    const start = source.indexOf(from);

    if (start === -1) {
      throw new Error("anchor gone");
    }

    return studio.agent([{ end: start + from.length, file, insert: "Headwind", start }]);
  });

  expect(ok).toBe(true);

  const want = rev + 1;

  expect(await page.evaluate(() => window.__studio.revision())).toBe(want);

  // The live budget still holds: the selection plus a small budget.
  await page.waitForTimeout(500);

  const liveCount = await page.evaluate(() => window.__studio.hosts.size);

  expect(liveCount).toBeLessThanOrEqual(4);

  // Every board in view shows the new version within two seconds: live
  // ones in their frame (parallel reloads), idle ones in a fresh picture
  // each (the shared frame reshoots sequentially, ~0.3 s apiece, so six
  // idle neighbours need most of the window). The clock starts after the
  // edit resolves, so commit speed must not spend it.
  const deadline = Date.now() + 2000;
  let pending = [...seen];

  /* oxlint-disable eslint/no-await-in-loop -- each board is polled until its pixels land. */
  while (pending.length > 0 && Date.now() < deadline) {
    const still: string[] = [];

    for (const id of pending) {
      // eslint-disable-next-line no-await-in-loop -- boards update one at a time; the loop is the poll.
      const live = await page.evaluate(
        (board) => [...window.__studio.hosts.keys()].includes(board),
        id,
      );

      let done = false;

      if (live) {
        try {
          const handle = await page.$(`[data-artboard="${id}"] iframe[title]`);
          const frame = await handle?.contentFrame();

          // eslint-disable-next-line no-await-in-loop -- one frame read per live board per poll.
          done =
            (await frame?.evaluate(
              (marker: string) => (document.body.textContent ?? "").includes(marker),
              "Headwind",
            )) ?? false;
        } catch {
          done = false;
        }
      } else {
        // eslint-disable-next-line no-await-in-loop -- one picture check per idle board per poll.
        done =
          (await page.evaluate(
            ([board, wantRev]) => window.__studio.shots().get(board)?.rev === wantRev,
            [id, want] as const,
          )) ?? false;
      }

      if (!done) {
        still.push(id);
      }
    }

    pending = still;

    if (pending.length > 0) {
      // eslint-disable-next-line no-await-in-loop -- paced poll, not work.
      await page.waitForTimeout(100);
    }
  }
  /* oxlint-enable eslint/no-await-in-loop */

  expect(pending).toEqual([]);

  // The near off-screen board lost its picture but is skipped until it
  // comes near again: no fresh bitmap lands behind the loop.
  await page.waitForTimeout(10_000);

  const farRev = await page.evaluate(
    (id) => window.__studio.shots().get(id)?.rev ?? null,
    "features",
  );

  expect(farRev).not.toBe(want);

  // Panning there brings it into view and live: selecting keeps the board
  // in the live budget, so its frame boots straight into the new build.
  await page.evaluate((id) => window.__studio.center(id), "features");
  await page.waitForFunction((id) => [...window.__studio.hosts.keys()].includes(id), "features", {
    timeout: 60_000,
  });

  const liveBy = Date.now() + 30_000;
  let shown = false;

  /* oxlint-disable eslint/no-await-in-loop -- one frame read per poll until the new build boots. */
  while (!shown && Date.now() < liveBy) {
    try {
      const handle = await page.$('[data-artboard="features"] iframe[title]');
      const live = await handle?.contentFrame();

      // eslint-disable-next-line no-await-in-loop -- one frame read per poll.
      shown =
        (await live?.evaluate(
          (marker: string) => document.body.textContent.includes(marker),
          "Headwind",
        )) ?? false;
    } catch {
      shown = false;
    }

    if (!shown) {
      // eslint-disable-next-line no-await-in-loop -- paced poll, not work.
      await page.waitForTimeout(500);
    }
  }
  /* oxlint-enable eslint/no-await-in-loop */

  expect(shown).toBe(true);
}, 420_000);

test("a runtime error after load shows on the artboard and in the status line", async () => {
  await load(0);
  await page.evaluate((id) => window.__studio.center(id), "pricing");
  await page.waitForFunction((id) => [...window.__studio.hosts.keys()].includes(id), "pricing", {
    timeout: 60_000,
  });

  // A throw after load is not a failed boot: the frame reports it through
  // the typed inbox instead. The opaque origin mutes the message itself, so
  // this phase only proves the error surfaces with a way back.
  const ok = await page.evaluate(() => {
    const studio = window.__studio;
    const file = "pages/pricing.tsx";
    const source = String(studio.state().files.get(file));

    return studio.agent([
      {
        end: source.length,
        file,
        insert: '\nsetTimeout(() => {\n  throw new Error("boom-canvas-6");\n}, 500);\n',
        start: source.length,
      },
    ]);
  });

  expect(ok).toBe(true);

  // The artboard shows the error with a way back.
  await page.waitForSelector('[data-artboard="pricing"] button', {
    timeout: 60_000,
  });

  // On the card, not clipped away below it: the button's box sits inside
  // the card's box.
  const buttonBox = await page.locator('[data-artboard="pricing"] button').boundingBox();

  const cardBox = await page.locator('[data-artboard="pricing"]').boundingBox();

  if (!buttonBox || !cardBox) {
    throw new Error("no overlay box to compare");
  }

  expect(buttonBox.y).toBeGreaterThanOrEqual(cardBox.y);
  expect(buttonBox.y + buttonBox.height).toBeLessThanOrEqual(cardBox.y + cardBox.height);

  const statusAfterThrow =
    (await page.evaluate(() => document.querySelector('[role="status"]')?.textContent ?? "")) ?? "";

  expect(statusAfterThrow.length).toBeGreaterThan(0);

  // A throw during render keeps its message through the loader instead.
  const okRender = await page.evaluate(() => {
    const studio = window.__studio;
    const file = "pages/pricing.tsx";
    const source = String(studio.state().files.get(file));

    return studio.agent([
      {
        end: source.length,
        file,
        insert: 'export default function Poison() {\n  throw new Error("boom-canvas-6");\n}\n',
        start: 0,
      },
    ]);
  });

  expect(okRender).toBe(true);

  await page.waitForFunction(
    () =>
      (document.querySelector('[data-artboard="pricing"]')?.textContent ?? "").includes(
        "boom-canvas-6",
      ),
    null,
    { timeout: 60_000 },
  );

  // The status line carries it too.
  const status =
    (await page.evaluate(() => document.querySelector('[role="status"]')?.textContent ?? "")) ?? "";

  expect(status).toContain("boom-canvas-6");
}, 240_000);

test("text is edited in editor DOM: the frame never sees a keystroke", async () => {
  await load(0);
  await page.evaluate(() => window.__studio.setZoom(1));
  await page.evaluate((id) => window.__studio.center(id), "landing");
  await page.evaluate((id) => window.__studio.select(id), "landing");
  await page.waitForFunction((id) => window.__studio.hosts.has(id), "landing", {
    timeout: 60_000,
  });

  const entryFile = await page.evaluate(
    () =>
      window.__studio.state().manifest.artboards.find((board) => board.id === "landing")?.file ??
      "",
  );

  // Project code records every keystroke and paste it can see, capturing
  // first: a Module-level listener runs before the runtime's own. The
  // edit below must leave both logs empty.
  const recorder =
    "window.__rec = { keys: [], pastes: [] };\n" +
    'addEventListener("keydown", (event) => { window.__rec.keys.push(event.key); }, true);\n' +
    'addEventListener("paste", () => { window.__rec.pastes.push("paste"); }, true);\n';

  const poisoned = await page.evaluate(
    (args: { file: string; recorder: string }) => {
      const studio = window.__studio;

      return studio.agent([{ end: 0, file: args.file, insert: args.recorder, start: 0 }]);
    },
    { file: entryFile, recorder },
  );

  expect(poisoned).toBe(true);

  const frame = page.frameLocator('[data-artboard="landing"] iframe[title]');

  await expect
    .poll(() => frame.locator("body").evaluate(() => "__rec" in window), {
      timeout: 60_000,
    })
    .toBe(true);

  // The first marked element with text may not be editable; try each
  // candidate until the editor overlay opens over the live frame.
  const overlay = page.locator('[data-artboard="landing"] [data-text-overlay]');

  let opened = false;

  /* oxlint-disable eslint/no-await-in-loop -- candidates are tried in order until one opens the editor overlay. */
  for (let index = 0; index < 8 && !opened; index += 1) {
    const box = await frame.locator("[data-areia-source]").nth(index).boundingBox();

    if (!box) {
      break;
    }

    await page.mouse.dblclick(box.x + box.width / 2, box.y + box.height / 2);
    await page.waitForTimeout(1200);
    opened = (await overlay.count()) === 1;

    if (!opened) {
      await page.keyboard.press("Escape");
    }
  }
  /* oxlint-enable eslint/no-await-in-loop */

  expect(opened).toBe(true);

  // The opened text may live in a shared file, not the board's own entry:
  // every assertion below targets the file that actually opened.
  const file = await page.evaluate(() => {
    // SAFETY: openText stores the opened locator as the selection.
    const element = window.__studio.selected().element as {
      file: string;
    } | null;

    if (!element) {
      throw new Error("no text selection");
    }

    return element.file;
  });

  // The overlay lives in editor DOM, and the frame never made anything
  // editable: pasted and typed secrets have nowhere to leak to.
  expect(
    await frame
      .locator("body")
      .evaluate(() => document.querySelector("[contenteditable]") !== null),
  ).toBe(false);

  await page.keyboard.type(" Fjord");

  // Read before committing: the commit reloads the frame, so only the
  // still-loaded document can testify it saw nothing.
  const seen = await frame.locator("body").evaluate(() => ({
    // SAFETY: the recorder the test installed is the only __rec shape here.
    keys: (window as { __rec?: { keys?: string[] } }).__rec?.keys ?? [],
    // SAFETY: the recorder the test installed is the only __rec shape here.
    pastes: (window as { __rec?: { pastes?: string[] } }).__rec?.pastes ?? [],
  }));

  expect(seen).toEqual({ keys: [], pastes: [] });

  await page.keyboard.press("Enter");

  await expect
    .poll(
      () => page.evaluate((name: string) => String(window.__studio.state().files.get(name)), file),
      { timeout: 60_000 },
    )
    .toContain(" Fjord");

  // The live artboard reloads into the new build and shows the result.
  await expect
    .poll(() => frame.locator("body").evaluate(() => document.body.textContent ?? ""), {
      timeout: 60_000,
    })
    .toContain(" Fjord");

  // Undo brings the old text back, on disk and on pixels.
  expect(await page.evaluate(() => window.__studio.undo())).toBe(true);

  await expect
    .poll(
      () => page.evaluate((name: string) => String(window.__studio.state().files.get(name)), file),
      { timeout: 60_000 },
    )
    .not.toContain(" Fjord");

  await expect
    .poll(() => frame.locator("body").evaluate(() => document.body.textContent ?? ""), {
      timeout: 60_000,
    })
    .not.toContain(" Fjord");

  // Redo restores the committed edit.
  expect(await page.evaluate(() => window.__studio.redo())).toBe(true);

  await expect
    .poll(
      () => page.evaluate((name: string) => String(window.__studio.state().files.get(name)), file),
      { timeout: 60_000 },
    )
    .toContain(" Fjord");

  // Escape drops the draft: the file keeps only the committed edit.
  const beforeEscape = await page.evaluate(
    (name: string) => String(window.__studio.state().files.get(name)),
    file,
  );

  await page.evaluate((id) => window.__studio.center(id), "landing");

  let reopened = false;

  /* oxlint-disable eslint/no-await-in-loop -- same candidate walk for the cancel path. */
  for (let index = 0; index < 8 && !reopened; index += 1) {
    const box = await frame.locator("[data-areia-source]").nth(index).boundingBox();

    if (!box) {
      break;
    }

    await page.mouse.dblclick(box.x + box.width / 2, box.y + box.height / 2);
    await page.waitForTimeout(1200);
    reopened = (await overlay.count()) === 1;
  }
  /* oxlint-enable eslint/no-await-in-loop */

  expect(reopened).toBe(true);

  await page.keyboard.type("XX-dropped");
  await page.keyboard.press("Escape");

  await expect.poll(() => overlay.count(), { timeout: 10_000 }).toBe(0);

  expect(
    await page.evaluate((name: string) => String(window.__studio.state().files.get(name)), file),
  ).toBe(beforeEscape);
}, 240_000);

test("shift turns the mouse wheel sideways, whichever axis the system reports", async () => {
  await load(0);
  await page.waitForSelector("[data-artboard]", { timeout: 60_000 });

  const canvas = await page.locator("[data-canvas]").first().boundingBox();
  const card = page.locator("[data-artboard]").first();

  if (!canvas) {
    throw new Error("the canvas has no box");
  }

  const at = async (): Promise<{ x: number; y: number }> => {
    await page.waitForTimeout(200);
    const box = await card.boundingBox();

    return { x: Math.round(box?.x ?? 0), y: Math.round(box?.y ?? 0) };
  };

  await page.mouse.move(canvas.x + canvas.width / 2, canvas.y + canvas.height / 2);

  const start = await at();
  await page.mouse.wheel(0, 100);
  const down = await at();
  expect(down).toEqual({ x: start.x, y: start.y - 100 });

  await page.keyboard.down("Shift");
  await page.mouse.wheel(0, 100);
  const side = await at();
  await page.mouse.wheel(100, 0);
  const swapped = await at();
  await page.keyboard.up("Shift");

  expect(side).toEqual({ x: down.x - 100, y: down.y });
  expect(swapped).toEqual({ x: side.x - 100, y: down.y });
}, 120_000);

test("pans render no card, one picture renders one card, selection renders two", async () => {
  await load(0);
  await page.evaluate(() => window.__studio.setZoom(1));
  await page.evaluate((id) => window.__studio.center(id), "landing");
  await page.evaluate((id) => window.__studio.select(id), "landing");
  await page.waitForFunction((id) => window.__studio.hosts.has(id), "landing", {
    timeout: 60_000,
  });
  // Full settle: every board is live or pictured at the current zoom, so
  // no background arrival can render a card mid-assertion.
  await page.waitForFunction(() => window.__studio.quiescent(), null, {
    timeout: 300_000,
  });
  await page.waitForTimeout(1000);

  // Pan inside the range with synthetic wheels (no hover): the layer
  // transform moves, no card and not even the canvas re-renders.
  await page.evaluate(() => window.__studio.resetRenderCounts());
  await page.evaluate(() => {
    const canvas = document.querySelector("[data-canvas]");

    for (let i = 0; i < 20; i += 1) {
      canvas?.dispatchEvent(
        new WheelEvent("wheel", {
          bubbles: true,
          cancelable: true,
          deltaX: 5,
          deltaY: 3,
        }),
      );
    }
  });
  await page.waitForTimeout(500);

  const panned = await page.evaluate(() => window.__studio.renderCounts());
  expect(panned.canvas).toBe(0);
  expect(panned.cards).toEqual([]);

  // One picture cycling on one board re-renders that card alone: the drop
  // write renders it once, the arrival write renders it once more, and no
  // other card renders at all. One write, one render, one card.
  const idle = await page.evaluate(() =>
    window.__studio.visible().find((id) => !window.__studio.hosts.has(id)),
  );

  if (!idle) {
    throw new Error("no idle board in view");
  }

  await page.evaluate(() => window.__studio.resetRenderCounts());

  const before = await page.evaluate((id) => window.__studio.shots().get(id)?.rev ?? -1, idle);

  await page.evaluate((id) => window.__studio.reshot(id), idle);
  await page.waitForFunction(
    ({ id, rev }: { id: string; rev: number }) =>
      (window.__studio.shots().get(id)?.rev ?? -1) !== rev,
    { id: idle, rev: before },
    { timeout: 60_000 },
  );
  await page.waitForTimeout(500);

  const pictured = await page.evaluate(() => window.__studio.renderCounts());
  expect(pictured.cards).toEqual([[idle, 2]]);

  // Moving the selection re-renders the old card and the new one only.
  const other = await page.evaluate(
    ({ skip, skip2 }: { skip: string; skip2: string }) =>
      window.__studio.visible().find((id) => id !== skip && id !== skip2),
    { skip: "landing", skip2: idle },
  );

  if (!other) {
    throw new Error("no second board in view");
  }

  await page.evaluate(() => window.__studio.resetRenderCounts());
  await page.evaluate((id) => window.__studio.select(id), other);
  await page.waitForTimeout(500);

  const moved = await page.evaluate(() => window.__studio.renderCounts());
  expect(new Map(moved.cards)).toEqual(
    new Map([
      ["landing", 1],
      [other, 1],
    ]),
  );
}, 300_000);

test("an open text editor keeps focus, text and caret while pictures arrive", async () => {
  await load(0);
  await page.evaluate(() => window.__studio.setZoom(1));
  await page.evaluate((id) => window.__studio.center(id), "landing");
  await page.evaluate((id) => window.__studio.select(id), "landing");
  await page.waitForFunction((id) => window.__studio.hosts.has(id), "landing", {
    timeout: 60_000,
  });

  const frame = page.frameLocator('[data-artboard="landing"] iframe[title]');
  const overlay = page.locator('[data-artboard="landing"] [data-text-overlay]');

  let opened = false;

  /* oxlint-disable eslint/no-await-in-loop -- candidates are tried in order until one opens the editor overlay. */
  for (let index = 0; index < 8 && !opened; index += 1) {
    const box = await frame.locator("[data-areia-source]").nth(index).boundingBox();

    if (!box) {
      break;
    }

    await page.mouse.dblclick(box.x + box.width / 2, box.y + box.height / 2);
    await page.waitForTimeout(1200);
    opened = (await overlay.count()) === 1;
  }
  /* oxlint-enable eslint/no-await-in-loop */

  expect(opened).toBe(true);

  await page.keyboard.type(" Fjord");
  await page.evaluate(() => window.__studio.resetRenderCounts());

  // Thirty pictures land on another board while the editor stays open.
  const idle = await page.evaluate(() =>
    window.__studio.visible().find((id) => !window.__studio.hosts.has(id)),
  );

  if (!idle) {
    throw new Error("no idle board in view");
  }

  /* oxlint-disable eslint/no-await-in-loop -- each reshoot awaits its own arrival; the count is the assertion. */
  for (let round = 0; round < 30; round += 1) {
    const rev = await page.evaluate((id) => window.__studio.shots().get(id)?.rev ?? -1, idle);

    await page.evaluate((id) => window.__studio.reshot(id), idle);
    await page.waitForFunction(
      ({ id, want }: { id: string; want: number }) =>
        (window.__studio.shots().get(id)?.rev ?? -1) !== want,
      { id: idle, want: rev },
      { timeout: 60_000 },
    );
  }
  /* oxlint-enable eslint/no-await-in-loop */

  // The editor kept focus, the typed text and the caret at the end.
  const editor = await page.evaluate(() => {
    const active = document.activeElement;

    const input =
      active instanceof HTMLTextAreaElement && Object.hasOwn(active.dataset, "textOverlay")
        ? active
        : null;

    return {
      focused: input !== null,
      start: input?.selectionStart ?? null,
      value: input?.value ?? "",
    };
  });

  expect(editor.focused).toBe(true);
  expect(editor.value).toContain(" Fjord");
  expect(editor.start).toBe(editor.value.length);

  // Typing alone never commits: the file is untouched without Enter.
  const file = await page.evaluate(
    () =>
      window.__studio.state().manifest.artboards.find((board) => board.id === "landing")?.file ??
      "",
  );

  expect(
    String(await page.evaluate((name: string) => window.__studio.state().files.get(name), file)),
  ).not.toContain(" Fjord");

  // And the editing card itself never re-rendered for another board.
  const counts = await page.evaluate(() => window.__studio.renderCounts());
  expect(new Map(counts.cards).get("landing") ?? 0).toBe(0);
}, 300_000);

/** Which of the floating tools and side panels lie on top of each other. */
const overlaps = async (): Promise<readonly string[]> => {
  const parts = await Promise.all(
    ["[data-layers]", "[data-panel]", "[data-insert]", "[data-timeline]"].map(async (part) => ({
      part,
      box: (await page.locator(part).count()) === 0 ? null : await page.locator(part).boundingBox(),
    })),
  );

  return parts.flatMap(({ part, box }, index) =>
    parts
      .slice(index + 1)
      .flatMap((other) =>
        box &&
        other.box &&
        box.x < other.box.x + other.box.width &&
        other.box.x < box.x + box.width &&
        box.y < other.box.y + other.box.height &&
        other.box.y < box.y + box.height
          ? [`${part} ${other.part}`]
          : [],
      ),
  );
};

test("narrow screens drop or make room for the tools, and frames stay loaded", async () => {
  await load(0);
  await page.waitForSelector('[data-artboard="landing"] iframe[title]');
  const card = await page.$('[data-artboard="landing"] iframe[title]');
  const frame = await card?.contentFrame();
  await expect.poll(() => frame?.evaluate(() => document.body.textContent)).toContain("Northwind");
  // A frame that is moved in the page starts over and forgets this.
  await frame?.evaluate(() => Object.assign(window, { kept: true }));

  const count = (name: string): Promise<number> => page.getByRole("button", { name }).count();
  const tools = page.locator("[data-layers], [data-insert], [data-panel], [data-handle-edge]");

  await page.getByRole("button", { name: "Hide layers" }).click();
  await page.getByRole("button", { name: "Show layers" }).click();

  await page.setViewportSize({ height: 844, width: 390 });
  await expect.poll(() => tools.count()).toBe(0);
  expect(await count("Keyboard shortcuts")).toBe(0);
  expect(await count("Export")).toBe(0);

  // Room for one side panel: Properties until the layers list is asked for.
  await page.setViewportSize({ height: 1000, width: 700 });
  await expect.poll(() => page.locator("[data-insert]").count()).toBe(1);
  expect(await page.locator("[data-layers]").count()).toBe(0);
  expect(await overlaps()).toEqual([]);
  await page.getByRole("button", { name: "Show layers" }).click();
  await expect.poll(() => page.locator("[data-panel]").count()).toBe(0);
  expect(await overlaps()).toEqual([]);

  await page.setViewportSize({ height: 800, width: 1100 });
  await expect.poll(() => page.locator("[data-panel]").count()).toBe(1);
  expect(await page.locator("[data-layers]").count()).toBe(1);
  expect(await overlaps()).toEqual([]);

  await page.setViewportSize({ height: 1080, width: 1920 });
  expect(await frame?.evaluate(() => "kept" in window)).toBe(true);
}, 120_000);

test("the page never threw", () => {
  // The runtime-error test above deliberately throws in project code twice;
  // the card and the status line surface both through the typed inbox, and
  // the platform still reports each uncaught frame exception here. Those two
  // are the suite's own doing; anything else is a real crash.
  expect(problems.filter((message) => message !== "boom-canvas-6")).toEqual([]);
});
