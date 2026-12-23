import { execFile } from "node:child_process";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { promisify } from "node:util";

import stylexVite from "@stylexjs/unplugin/vite";
import { chromium } from "playwright";
import type { Browser, Page } from "playwright";
import { createServer } from "vite";
import type { ViteDevServer } from "vite";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";

const fixture = path.join(import.meta.dirname, "stage");

let browser: Browser;
let directory: string;
let server: ViteDevServer;
let origin: string;

beforeAll(async () => {
  directory = await mkdtemp(path.join(tmpdir(), "areia-stage-"));
  server = await createServer({
    esbuild: { jsx: "automatic", jsxImportSource: "ilha" },
    logLevel: "silent",
    plugins: [stylexVite({ devMode: "full", useCSSLayers: true })],
    publicDir: path.join(fixture, "public"),
    root: fixture,
    server: {
      fs: { allow: [fixture, path.join(fixture, "../..")] },
      port: 0,
    },
  });
  await server.listen();
  const url = server.resolvedUrls?.local[0];

  if (url === undefined) {
    throw new Error("dev server has no local url");
  }

  origin = url;
  browser = await chromium.launch();
}, 120_000);

afterAll(async () => {
  await browser?.close();
  await server?.close();
  await rm(directory, { force: true, recursive: true });
});

const pageFor = async (view: string): Promise<Page> => {
  const page = await browser.newPage({ viewport: { height: 180, width: 320 } });
  await page.goto(`${origin}index.html?view=${view}`);
  await page.waitForFunction(() => window.__areia !== undefined);
  // Hold wall-clock time near zero; every stop and seek sets absolute times.
  await page.evaluate(() => window.__areia.freeze());

  return page;
};

/** Pixels of `image` outside the 3x3 neighbourhood range of `site`. */
const strayPixels = (page: Page, site: string, image: string): Promise<number> => {
  const shots: [string, string] = [site, image];

  return page.evaluate(async ([siteShot, imageShot]: [string, string]) => {
    // oxlint-disable-next-line unicorn/consistent-function-scoping -- decode runs in the browser, so it must be defined inside evaluate.
    const decode = async (base64: string): Promise<ImageData> => {
      const response = await fetch(`data:image/png;base64,${base64}`);
      const bitmap = await createImageBitmap(await response.blob());
      const canvas = new OffscreenCanvas(bitmap.width, bitmap.height);
      const context = canvas.getContext("2d");

      if (context === null) {
        throw new Error("2d context is unavailable");
      }

      context.drawImage(bitmap, 0, 0);

      return context.getImageData(0, 0, bitmap.width, bitmap.height);
    };

    const a = await decode(siteShot);
    const b = await decode(imageShot);

    if (a.width !== b.width || a.height !== b.height) {
      return Number.POSITIVE_INFINITY;
    }

    const isStray = (x: number, y: number): boolean => {
      for (let channel = 0; channel < 3; channel += 1) {
        let low = 255;
        let high = 0;

        for (let near = 0; near < 9; near += 1) {
          const row = y - 1 + Math.floor(near / 3);
          const column = x - 1 + (near % 3);
          const value = a.data[(row * a.width + column) * 4 + channel] ?? 0;
          low = Math.min(low, value);
          high = Math.max(high, value);
        }

        const actual = b.data[(y * b.width + x) * 4 + channel] ?? 0;

        if (actual < low - 2 || actual > high + 2) {
          return true;
        }
      }

      return false;
    };

    let count = 0;

    for (let y = 1; y < a.height - 1; y += 1) {
      for (let x = 1; x < a.width - 1; x += 1) {
        count += Number(isStray(x, y));
      }
    }

    return count;
  }, shots);
};

const seekClock = (page: Page, ms: number): Promise<void> =>
  page.evaluate((at: number) => window.__areia.seekClock(at), ms);

const rect = (page: Page, selector: string): Promise<{ height: number; width: number } | null> =>
  page.evaluate((query: string) => window.__areia.rect(query), selector);

test("random seek equals sequential for nested clips, past the end and back", async () => {
  const page = await pageFor("nested");

  const draw = async (history: readonly number[]): Promise<Map<number, Buffer>> => {
    await page.evaluate((name: string) => window.__areia.openStage(name), "nested");

    const frames = new Map<number, Buffer>();

    for (const at of history) {
      // oxlint-disable-next-line eslint/no-await-in-loop -- seeks must run in order; the history is the test.
      const shot = await page.evaluate((ms: number) => window.__areia.drawStage(ms), at);

      frames.set(at, Buffer.from(shot, "base64"));
    }

    await page.evaluate(() => window.__areia.disposeStage());

    return frames;
  };

  const sequential = [0, 400, 900, 1100, 1600, 2100, 2400, 1800, 1200, 3200, 500, 1200];

  const shuffled = [2900, 100, 2400, 0, 3100, 1600, 500, 3200, 2100, 400, 900, 1200];

  // Sequential: two stages on one page would fight over the shared canvas.
  const fromSequential = await draw(sequential);
  const fromShuffled = await draw(shuffled);

  for (const [at, frame] of fromSequential) {
    const other = fromShuffled.get(at);

    if (other === undefined) {
      continue;
    }

    expect(frame.equals(other)).toBe(true);
  }

  await page.close();
}, 120_000);

test("direct seek matches stepped seek at clip edges", async () => {
  const page = await pageFor("nested");

  for (const at of [0, 999, 1000, 1500, 2300, 3000, 3999]) {
    // oxlint-disable-next-line eslint/no-await-in-loop -- stages share one page and must run in order.
    const direct = await page.evaluate(async (ms: number) => {
      await window.__areia.openStage("nested");
      const shot = await window.__areia.drawStage(ms);
      window.__areia.disposeStage();

      return shot;
    }, at);

    // oxlint-disable-next-line eslint/no-await-in-loop -- stages share one page and must run in order.
    const stepped = await page.evaluate(async (ms: number) => {
      await window.__areia.openStage("nested");

      for (let step = 0; step <= ms; step += 250) {
        // oxlint-disable-next-line eslint/no-await-in-loop -- stepped seeks must run in order.
        await window.__areia.drawStage(step);
      }

      const shot = await window.__areia.drawStage(ms);
      window.__areia.disposeStage();

      return shot;
    }, at);

    expect(Buffer.from(direct, "base64").equals(Buffer.from(stepped, "base64"))).toBe(true);
  }

  await page.close();
}, 120_000);

test("clip content is hidden outside its window", async () => {
  const page = await pageFor("nested");
  const outer = "[data-testid=outer-box]";
  const inner = "[data-testid=inner-box]";

  await seekClock(page, 0);
  expect(await rect(page, outer)).toEqual({ height: 0, width: 0 });
  await seekClock(page, 999);
  expect(await rect(page, outer)).toEqual({ height: 0, width: 0 });
  await seekClock(page, 1000);
  expect(await rect(page, outer)).toEqual({ height: 40, width: 40 });
  expect(await rect(page, inner)).toEqual({ height: 0, width: 0 });
  await seekClock(page, 1500);
  expect(await rect(page, inner)).toEqual({ height: 24, width: 24 });
  await seekClock(page, 2300);
  expect(await rect(page, inner)).toEqual({ height: 0, width: 0 });
  expect(await rect(page, outer)).toEqual({ height: 40, width: 40 });
  await seekClock(page, 3000);
  expect(await rect(page, outer)).toEqual({ height: 0, width: 0 });
  await seekClock(page, 1200);
  expect(await rect(page, outer)).toEqual({ height: 40, width: 40 });
  await page.close();
});

test("an atom rerenders inside a clip", async () => {
  const page = await pageFor("counter");
  const button = "[data-testid=btn]";

  await seekClock(page, 0);
  await page.evaluate((query: string) => window.__areia.click(query), button);
  await seekClock(page, 1500);
  expect(await page.evaluate((query: string) => window.__areia.text(query), button)).toBe(
    "count:1",
  );
  await page.evaluate((query: string) => window.__areia.click(query), button);
  await seekClock(page, 1500);
  expect(await page.evaluate((query: string) => window.__areia.text(query), button)).toBe(
    "count:2",
  );
  await page.close();
});

test("readAudio resolves absolute starts cut off at clip ends", async () => {
  const page = await pageFor("song");
  const tracks = await page.evaluate(() => window.__areia.readAudio());

  expect(tracks).toEqual([
    {
      duration: 1000,
      fadeIn: 100,
      fadeOut: 100,
      offset: 0,
      src: "/tone.wav",
      start: 1000,
      volume: 0.8,
    },
    {
      duration: 400,
      fadeIn: 0,
      fadeOut: 0,
      offset: 0,
      src: "/tone.wav",
      start: 700,
      volume: 1,
    },
  ]);
  expect(
    await page.evaluate(
      (query: string) => window.__areia.clipOffsetOf(query),
      "[data-testid=inner-box]",
    ),
  ).toBeNull();
  await page.close();

  const nestedPage = await pageFor("nested");

  expect(
    await nestedPage.evaluate(
      (query: string) => window.__areia.clipOffsetOf(query),
      "[data-testid=outer-box]",
    ),
  ).toBe(1000);
  expect(
    await nestedPage.evaluate(
      (query: string) => window.__areia.clipOffsetOf(query),
      "[data-testid=inner-box]",
    ),
  ).toBe(1500);
  await nestedPage.close();
});

interface ProbeStream {
  readonly avg_frame_rate?: string;
  readonly codec_name: string;
  readonly height?: number;
  readonly nb_frames?: string;
  readonly width?: number;
}

interface Probe {
  readonly format: { readonly duration: string };
  readonly streams: ProbeStream[];
}

const run = promisify(execFile);

const ffprobe = async (file: string): Promise<Probe> => {
  const { stdout } = await run("ffprobe", [
    "-v",
    "error",
    "-show_streams",
    "-show_format",
    "-of",
    "json",
    file,
  ]);

  // SAFETY: ffprobe is asked for JSON with streams and format, which it always prints.
  return JSON.parse(stdout) as Probe;
};

const rms = (samples: Int16Array, from: number, to: number): number => {
  let sum = 0;

  for (let index = from; index < to; index += 1) {
    const sample = (samples[index] ?? 0) / 32_768;
    sum += sample * sample;
  }

  return Math.sqrt(sum / (to - from));
};

test("video export has the frames, fps, duration and an audible audio track", async () => {
  const page = await pageFor("song");
  const mp4 = path.join(directory, "song.mp4");
  await writeFile(
    mp4,
    Buffer.from(await page.evaluate(() => window.__areia.exportVideo("song")), "base64"),
  );
  await page.close();

  const probe = await ffprobe(mp4);
  const [video, audio] = probe.streams;

  expect(video?.codec_name).toBe("h264");
  expect([video?.width, video?.height]).toEqual([320, 180]);
  expect(video?.avg_frame_rate).toBe("30/1");

  if (video?.nb_frames !== undefined) {
    expect(video.nb_frames).toBe("90");
  }

  expect(Math.abs(Number(probe.format.duration) - 3)).toBeLessThan(0.15);
  expect(audio?.codec_name).toBe("aac");

  const pcm = path.join(directory, "song.raw");
  await run("ffmpeg", [
    "-y",
    "-v",
    "error",
    "-i",
    mp4,
    "-vn",
    "-ar",
    "48000",
    "-ac",
    "1",
    "-f",
    "s16le",
    "-acodec",
    "pcm_s16le",
    pcm,
  ]);

  const bytes = await readFile(pcm);

  const samples = new Int16Array(bytes.buffer, bytes.byteOffset, Math.floor(bytes.length / 2));

  expect(rms(samples, 4800, 28_800)).toBeLessThan(0.05);
  expect(rms(samples, 67_200, 91_200)).toBeGreaterThan(0.2);
}, 180_000);

test("a still equals the live page stopped at the same time", async () => {
  for (const at of [0, 1200, 2500]) {
    // oxlint-disable-next-line eslint/no-await-in-loop -- each timestamp needs a fresh page.
    const live = await pageFor("nested");
    // oxlint-disable-next-line eslint/no-await-in-loop -- the stop must run in order.
    await live.evaluate((ms: number) => window.__areia.stopAt(ms), at);

    // oxlint-disable-next-line eslint/no-await-in-loop -- the screenshot needs the stop.
    const shot = await live.screenshot();

    // oxlint-disable-next-line eslint/no-await-in-loop -- the still needs its own stage.
    const still = await live.evaluate((ms: number) => window.__areia.exportStill("nested", ms), at);

    // oxlint-disable-next-line eslint/no-await-in-loop -- the comparison needs the pixels.
    const stray = await strayPixels(live, shot.toString("base64"), still);

    // oxlint-disable-next-line eslint/no-await-in-loop -- the page must close before the next timestamp.
    await live.close();

    expect(stray).toBe(0);
  }
}, 120_000);

test("export is identical at deviceScaleFactor 1 and 2", async () => {
  const one = await browser.newPage({ viewport: { height: 180, width: 320 } });
  await one.goto(`${origin}index.html?view=nested`);

  const two = await browser.newPage({
    deviceScaleFactor: 2,
    viewport: { height: 180, width: 320 },
  });

  await two.goto(`${origin}index.html?view=nested`);

  const [first, second] = await Promise.all([
    one.evaluate((ms: number) => window.__areia.exportStill("nested", ms), 1200),
    two.evaluate((ms: number) => window.__areia.exportStill("nested", ms), 1200),
  ]);

  expect(first).toBe(second);
  await one.close();
  await two.close();
});

test("export is identical when the page is shown scaled down with a transform", async () => {
  const plain = await pageFor("nested");

  const expected = await plain.evaluate(
    (ms: number) => window.__areia.exportStill("nested", ms),
    1200,
  );

  const framed = await browser.newPage({
    viewport: { height: 400, width: 800 },
  });

  await framed.goto(`${origin}index.html?view=nested`);

  const actual = await framed.evaluate(async (url: string) => {
    const frame = document.createElement("iframe");
    frame.style.cssText =
      "width:320px;height:180px;transform:scale(0.5);transform-origin:top left;";
    frame.src = url;
    document.body.append(frame);
    const loaded = Promise.withResolvers<null>();
    frame.addEventListener("load", () => loaded.resolve(null));
    await loaded.promise;
    const api = frame.contentWindow?.__areia;

    if (api === undefined) {
      throw new Error("iframe has no stage api");
    }

    return api.exportStill("nested", 1200);
  }, `${origin}index.html?view=nested`);

  expect(actual).toBe(expected);
  await plain.close();
  await framed.close();
});

test("an abort rejects the export with EXPORT_ABORTED", async () => {
  const page = await pageFor("song");

  const result = await page.evaluate(() => window.__areia.exportVideoAborted("song"));

  expect(result).toEqual({ code: "EXPORT_ABORTED", frames: 3 });
  await page.close();
}, 120_000);

test("export errors name Chrome and secure pages", async () => {
  const paint = await pageFor("nested");
  await paint.evaluate(() => {
    Reflect.deleteProperty(CanvasRenderingContext2D.prototype, "drawElementImage");
  });
  await expect(
    paint.evaluate((ms: number) => window.__areia.exportStill("nested", ms), 0),
  ).rejects.toThrow(/Chrome or Edge 157/u);
  await paint.close();

  const insecure = await pageFor("song");
  await insecure.evaluate(() => {
    Reflect.set(globalThis, "VideoEncoder", undefined);
  });
  await expect(insecure.evaluate(() => window.__areia.exportVideo("song"))).rejects.toThrow(
    /HTTPS or localhost/u,
  );
  await insecure.close();
});

test("seeking 200 elements stays cheap", async () => {
  const page = await pageFor("many");

  const median = await page.evaluate(() => {
    const times: number[] = [];

    for (let round = 0; round < 5; round += 1) {
      const start = performance.now();
      window.__areia.seekClock((round * 400) % 2000);
      times.push(performance.now() - start);
    }

    return times.toSorted((a, b) => a - b)[2] ?? 0;
  });

  expect(median).toBeLessThan(1000);
  expect(await rect(page, "main > div")).not.toEqual({ height: 0, width: 0 });
  await page.close();
});

test("a video in a clip uses local time", async () => {
  const page = await pageFor("video");
  await page.evaluate((name: string) => window.__areia.openStage(name), "video");
  await page.evaluate((ms: number) => window.__areia.drawStage(ms), 1500);

  const at = await page.evaluate(
    (query: string) => window.__areia.stageVideoTime(query),
    "[data-testid=vid]",
  );

  if (at === null) {
    throw new Error("video has no currentTime");
  }

  expect(Math.abs(at - 1)).toBeLessThan(0.2);
  await page.evaluate((ms: number) => window.__areia.drawStage(ms), 200);

  const early = await page.evaluate(
    (query: string) => window.__areia.stageVideoTime(query),
    "[data-testid=vid]",
  );

  if (early === null) {
    throw new Error("video has no currentTime");
  }

  expect(early).toBeLessThan(0.2);
  await page.evaluate(() => window.__areia.disposeStage());
  await page.close();
}, 60_000);
