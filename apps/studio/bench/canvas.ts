/**
 * How smooth the canvas is with real artboards. Needs a built app served by
 * `vp preview`: node bench/canvas.ts http://localhost:5259 [copies] [flat]
 */
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { loadavg } from "node:os";

import { chromium } from "playwright";
import type { CDPSession, Page } from "playwright";

const [url = "http://localhost:5259", copies = "0", flat = "0"] = process.argv.slice(2);

const quantile = (values: readonly number[], at: number): number => {
  const sorted = values.toSorted((a, b) => a - b);

  return Number((sorted[Math.floor(at * (sorted.length - 1))] ?? 0).toFixed(1));
};

const summary = (values: readonly number[]) => ({
  count: values.length,
  max: quantile(values, 1),
  p50: quantile(values, 0.5),
  p95: quantile(values, 0.95),
  p99: quantile(values, 0.99),
});

const browser = await chromium.launch({
  args: ["--enable-gpu", "--ignore-gpu-blocklist", "--use-angle=vulkan"],
  channel: "chromium",
});

const page = await browser.newPage({ viewport: { height: 1080, width: 1920 } });
const problems: string[] = [];

page.on("pageerror", ({ message }) => problems.push(message));

/** Display vsyncs that never drew, counted from a Chromium trace. */
const droppedIn = (events: readonly { name?: unknown }[]): number => {
  let begin = 0;
  let draw = 0;

  for (const event of events) {
    if (event.name === "DisplayScheduler::BeginFrame") {
      begin += 1;
    } else if (event.name === "DisplayScheduler::DrawAndSwap") {
      draw += 1;
    }
  }

  return Math.max(0, begin - draw);
};

/** Time between frames while `work` runs, plus the trace's dropped count. */
const frames = async (work: () => Promise<void>) => {
  const cdp: CDPSession = await page.context().newCDPSession(page);

  await cdp.send("Tracing.start", {
    traceConfig: {
      includedCategories: ["cc", "devtools.timeline", "disabled-by-default-cc.debug", "viz"],
    },
    transferMode: "ReturnAsStream",
  });

  await page.evaluate(`
    window.__gaps = []; window.__last = 0; window.__run = true;
    const tick = (now) => {
      if (window.__last) window.__gaps.push(now - window.__last);
      window.__last = now;
      if (window.__run) requestAnimationFrame(tick);
    };
    requestAnimationFrame(tick);
  `);
  await work();

  const gaps = summary(await page.evaluate<number[]>("window.__run = false, window.__gaps"));

  const gate = Promise.withResolvers<{ stream: string }>();

  cdp.once("Tracing.tracingComplete", (payload) => gate.resolve(payload));
  await cdp.send("Tracing.end");

  const { stream } = await gate.promise;
  let text = "";
  let handle: string | undefined = stream;

  while (handle !== undefined) {
    // eslint-disable-next-line no-await-in-loop -- the trace streams back in chunks.
    const chunk = await cdp.send("IO.read", { handle });

    text += chunk.data;
    const done = chunk.eof;

    if (done) {
      // eslint-disable-next-line no-await-in-loop -- the trace streams back in chunks; close follows the last read.
      await cdp.send("IO.close", { handle });
      handle = undefined;
    }
  }

  await cdp.detach();

  const parsed: unknown = JSON.parse(text);

  if (
    !parsed ||
    // eslint-disable-next-line anti-slop/no-runtime-typeof -- this IS the boundary parse: Chromium's trace JSON is validated here, and every consumer branches on the counted output.
    typeof parsed !== "object" ||
    !("traceEvents" in parsed) ||
    !Array.isArray(parsed.traceEvents)
  ) {
    throw new Error("the chromium trace had no traceEvents");
  }

  const events = parsed.traceEvents.filter(
    (event: unknown): event is { name?: unknown } => !!event && typeof event === "object",
  );

  return { ...gaps, dropped: droppedIn(events) };
};

const wheel = async (target: Page, dx: number, dy: number, times: number) => {
  for (let step = 0; step < times; step += 1) {
    // eslint-disable-next-line no-await-in-loop -- paced input: each wheel tick needs its own frame.
    await target.mouse.wheel(dx, dy);
    // eslint-disable-next-line no-await-in-loop -- the pause between ticks is the measurement.
    await target.waitForTimeout(8);
  }
};

const edit = (round: number, from: string) =>
  page.evaluate(
    `(() => {
      const studio = window.__studio;
      const file = "pages/pricing.tsx";
      const start = String(studio.state().files.get(file)).indexOf(${JSON.stringify(from)});
      if (start < 0) throw new Error("anchor gone");
      return studio.applyRemote({
        author: "bench", base: studio.revision(), id: "bench-${round}",
        edits: [{ file, start, end: start + ${from.length}, insert: "Fjord ${round}." }],
      });
    })()`,
  );

const started = performance.now();
const loadBefore = loadavg();

await page.goto(`${url}/?copies=${copies}${flat === "1" ? "&flat=1" : ""}`);

await page.waitForSelector("[data-artboard]");

const boards = await page.locator("[data-artboard]").count();

await page.waitForSelector("[data-artboard] iframe");

const firstMs = Math.round(performance.now() - started);

// The benchmark gates on the visible set only: every artboard in the DOM
// shows its live frame or its bitmap. Far off-screen bitmaps keep shooting
// in the background and must not gate the measurement. Flat mode puts all
// one thousand boards in the DOM, and the shared frame photographs them one
// at a time, so the ceiling covers that full pump.
await page.waitForFunction(
  "[...document.querySelectorAll('[data-artboard]')].every((el) => el.querySelector('canvas[data-picture], iframe[title]'))",
  null,
  { timeout: 300_000 },
);

const allMs = Math.round(performance.now() - started);

await page.waitForTimeout(1500);

const gpu = await page.evaluate<string>(`(() => {
  const gl = document.createElement("canvas").getContext("webgl");
  return gl ? gl.getParameter(gl.getExtension("WEBGL_debug_renderer_info").UNMASKED_RENDERER_WEBGL) : "none";
})()`);

const idle = await frames(() => page.waitForTimeout(1500));

await page.mouse.move(900, 600);

const pan = await frames(async () => {
  await wheel(page, 60, 40, 120);
  await wheel(page, -60, -40, 120);
});

// The trailing wait settles the sharpening reshoots outside the measured
// window: an idle page skips damage-less vsyncs, which would read as drops.
const zoom = await frames(async () => {
  await page.keyboard.down("Control");
  await wheel(page, 0, -40, 60);
  await wheel(page, 0, 40, 60);
  await page.keyboard.up("Control");
});

await page.waitForTimeout(1000);

// Pan and zoom may leave the edited board off-screen, where a correct app
// keeps no live frame: bring it into view and wait until its frame is in
// the page, so the edit rounds have pixels to wait for.
await page.evaluate(`window.__studio.center("pricing")`);

await page.waitForFunction(
  `document.querySelector('[data-artboard="pricing"] iframe[title]') !== null`,
  null,
  { timeout: 60_000 },
);

const edits: number[] = [];
let anchor = "Fjord";

const editRound = async (round: number): Promise<void> => {
  const text = `Fjord ${round}.`;
  const at = performance.now();
  await edit(round, anchor);
  anchor = text;

  const seen = async (): Promise<boolean> => {
    const hits = await Promise.all(
      page
        .frames()
        .slice(1)
        .map(async (frame) => {
          try {
            return await frame.evaluate<boolean>(
              `new Promise((done) => requestAnimationFrame(() => done(document.body.innerText.includes(${JSON.stringify(text)}))))`,
            );
          } catch {
            // A frame that is being replaced has nothing to show yet.
            return false;
          }
        }),
    );

    return hits.includes(true);
  };

  // eslint-disable-next-line no-await-in-loop -- poll until the pixels land; the loop is the assertion.
  while (!(await seen())) {
    if (performance.now() - at > 10_000) {
      throw new Error(`edit ${round} never showed up`);
    }
  }

  edits.push(performance.now() - at);
};

for (let round = 0; round < 12; round += 1) {
  // eslint-disable-next-line no-await-in-loop -- edits must land one at a time, 500 ms apart.
  await editRound(round);
  // eslint-disable-next-line no-await-in-loop -- the gap between edits is the reproduction.
  await page.waitForTimeout(500);
}

// The drag needs its target in the page too: the same pan and zoom may
// have moved it off-screen, and below 25% zoom the cards hide their drag
// handles. Zoom in and center it so the handle is visible.
await page.evaluate(`window.__studio.setZoom(1)`);

await page.evaluate(`window.__studio.center("landing")`);

await page.waitForSelector('[data-artboard="landing"] [data-handle]', {
  timeout: 60_000,
});

const handle = await page.locator('[data-artboard="landing"] [data-handle]').boundingBox();

const drag = await frames(async () => {
  if (!handle) {
    throw new Error("no artboard to drag");
  }

  const x = handle.x + 20;
  const y = handle.y + handle.height / 2;
  await page.mouse.move(x, y);
  await page.mouse.down();

  for (let step = 0; step < 500; step += 1) {
    // eslint-disable-next-line no-await-in-loop -- the drag path is one continuous gesture.
    await page.mouse.move(x + Math.sin(step / 40) * 300, y + Math.sin(step / 25) * 120);
    // eslint-disable-next-line no-await-in-loop -- paced input: each move needs its own frame.
    await page.waitForTimeout(8);

    if (step % 100 === 50) {
      // eslint-disable-next-line no-await-in-loop -- the mid-drag edit must apply before the drag continues.
      await edit(100 + step, anchor);
      anchor = `Fjord ${100 + step}.`;
    }
  }

  await page.mouse.up();
});

// Only the processes below this one: other browsers may run on the machine.
const own = new Set([process.pid]);

// A child is always listed after its parent when sorted by start time.
for (const line of execFileSync("ps", ["-eo", "pid=,ppid=", "--sort=start_time"], {
  encoding: "utf-8",
})
  .trim()
  .split("\n")) {
  const [pid = 0, parent = 0] = line.trim().split(/\s+/u).map(Number);

  if (own.has(parent)) {
    own.add(pid);
  }
}

own.delete(process.pid);

let megabytes = 0;

for (const pid of own) {
  try {
    // Pss shares memory between the processes that use it; Rss counts it in each.
    const rollup = readFileSync(`/proc/${pid}/smaps_rollup`, "utf-8");

    megabytes += Number(/^Pss:\s+(?<kb>\d+)/mu.exec(rollup)?.groups?.["kb"] ?? 0) / 1024;
  } catch {
    // The process ended in between, or belongs to the sandbox: nothing to add.
  }
}

console.log(
  JSON.stringify(
    {
      allMs,
      boards,
      copies: Number(copies),
      drag,
      editToPixels: summary(edits),
      firstMs,
      flat: flat === "1",
      gpu,
      idle,
      loadavg: { after: loadavg(), before: loadBefore },
      megabytes: Math.round(megabytes),
      pan,
      problems,
      zoom,
    },
    null,
    1,
  ),
);

await browser.close();
