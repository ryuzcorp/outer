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

const seekClock = (page: Page, ms: number): Promise<void> =>
  page.evaluate((at: number) => window.__areia.seekClock(at), ms);

const rect = (page: Page, selector: string): Promise<{ height: number; width: number } | null> =>
  page.evaluate((query: string) => window.__areia.rect(query), selector);

const shotAt = async (page: Page, ms: number): Promise<Buffer> => {
  await seekClock(page, ms);

  return page.screenshot();
};

/** The picture at each time, reached in the order given, on one page. */
const framesAfter = async (history: readonly number[]): Promise<Map<number, Buffer>> => {
  const page = await pageFor("nested");
  const frames = new Map<number, Buffer>();

  for (const at of history) {
    // oxlint-disable-next-line eslint/no-await-in-loop -- seeks must run in order; the history is the test.
    frames.set(at, await shotAt(page, at));
  }

  await page.close();

  return frames;
};

test("random seek equals sequential for nested clips, past the end and back", async () => {
  const sequential = [0, 400, 900, 1100, 1600, 2100, 2400, 1800, 1200, 3200, 500, 1200];
  const shuffled = [2900, 100, 2400, 0, 3100, 1600, 500, 3200, 2100, 400, 900, 1200];
  const fromSequential = await framesAfter(sequential);
  const fromShuffled = await framesAfter(shuffled);

  for (const [at, frame] of fromSequential) {
    const other = fromShuffled.get(at);

    if (other === undefined) {
      continue;
    }

    expect(frame.equals(other)).toBe(true);
  }
}, 120_000);

test("direct seek matches stepped seek at clip edges", async () => {
  for (const at of [0, 999, 1000, 1500, 2300, 3000, 3999]) {
    // oxlint-disable-next-line eslint/no-await-in-loop -- each time needs a fresh page.
    const direct = await pageFor("nested");
    // oxlint-disable-next-line eslint/no-await-in-loop -- one seek, then its picture.
    const expected = await shotAt(direct, at);
    // oxlint-disable-next-line eslint/no-await-in-loop -- pages close before the next time.
    await direct.close();

    // oxlint-disable-next-line eslint/no-await-in-loop -- each time needs a fresh page.
    const stepped = await pageFor("nested");

    for (let step = 0; step <= at; step += 250) {
      // oxlint-disable-next-line eslint/no-await-in-loop -- stepped seeks must run in order.
      await seekClock(stepped, step);
    }

    // oxlint-disable-next-line eslint/no-await-in-loop -- the last seek, then its picture.
    const actual = await shotAt(stepped, at);
    // oxlint-disable-next-line eslint/no-await-in-loop -- pages close before the next time.
    await stepped.close();

    expect(actual.equals(expected)).toBe(true);
  }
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
    Buffer.from(await page.evaluate(() => window.__areia.encodeVideo()), "base64"),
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

test("an abort rejects the video with EXPORT_ABORTED", async () => {
  const page = await pageFor("song");

  const result = await page.evaluate(() => window.__areia.encodeVideoAborted());

  expect(result).toEqual({ code: "EXPORT_ABORTED", frames: 3 });
  await page.close();
}, 120_000);

test("a browser without WebCodecs says it cannot make videos", async () => {
  const page = await pageFor("song");
  await page.evaluate(() => {
    Reflect.set(globalThis, "VideoEncoder", undefined);
  });
  await expect(page.evaluate(() => window.__areia.encodeVideo())).rejects.toThrow(
    /cannot make videos/u,
  );
  await page.close();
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
  const video = "[data-testid=vid]";

  const at = await page.evaluate((query: string) => window.__areia.syncVideo(query, 1500), video);

  expect(Math.abs((at ?? 9) - 1)).toBeLessThan(0.2);

  const early = await page.evaluate((query: string) => window.__areia.syncVideo(query, 200), video);

  expect(early ?? 9).toBeLessThan(0.2);
  await page.close();
}, 60_000);
