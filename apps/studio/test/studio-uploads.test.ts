/**
 * Uploads through the editor against the real worker: chooser, drop and
 * paste land and paint the uploaded pixels, a drop lands on the card it
 * hits, typing meanwhile keeps both in order, Replace swaps the file in
 * one undo step, a heading added elsewhere stays above the new file,
 * deleting the picture meanwhile says so, a renamed sound swaps too, alt
 * round-trips, a second tab sees the picture live, reload keeps it, every
 * refusal names the fix, the PNG holds the picture, a video carries the
 * sound, and the ZIP and the publish carry the exact bytes. Small files
 * throughout: size limits already prove at the routes.
 */
import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { promisify } from "node:util";
import { deflateSync } from "node:zlib";

import { unzipSync } from "fflate";
import { chromium } from "playwright";
import type { Browser, Page } from "playwright";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";
import { createTestApp } from "void/testing";

import { startFakeOuter } from "./fake-outer.ts";
import type { FakeOuter } from "./fake-outer.ts";
import { SECRET, provision, signIn } from "./live-app.ts";
import { buildApp } from "./serve.ts";
import "./studio-probe.ts";

const root = path.join(import.meta.dirname, "..");
let browser: Browser;
let outer: FakeOuter;
let app: Awaited<ReturnType<typeof createTestApp>>;
let base = "";
let directory = "";

/** CRC-32, for the PNG writer below: bit math is the algorithm. */
const crcTable = (() => {
  const table = new Uint32Array(256);

  for (let n = 0; n < 256; n += 1) {
    let c = n;

    for (let k = 0; k < 8; k += 1) {
      // eslint-disable-next-line no-bitwise -- CRC-32 is shifts and xors.
      c = c % 2 === 0 ? c >>> 1 : 0xed_b8_83_20 ^ (c >>> 1);
    }

    table[n] = c;
  }

  return table;
})();

const crc32 = (bytes: Uint8Array): number => {
  let c = 0xff_ff_ff_ff;

  for (const byte of bytes) {
    // eslint-disable-next-line no-bitwise -- CRC-32 is shifts and xors.
    c = (crcTable[(c ^ byte) & 0xff] ?? 0) ^ (c >>> 8);
  }

  // eslint-disable-next-line no-bitwise -- CRC-32 is shifts and xors.
  return (c ^ 0xff_ff_ff_ff) >>> 0;
};

const chunk = (type: string, data: Uint8Array): Buffer => {
  const body = Buffer.concat([Buffer.from(type, "latin1"), Buffer.from(data)]);
  const out = Buffer.alloc(12 + data.length);
  out.writeUInt32BE(data.length, 0);
  body.copy(out, 4);
  out.writeUInt32BE(crc32(body), 8 + data.length);

  return out;
};

/** A small PNG: the left half red, the right half blue. */
const png = (width: number, height: number): Buffer => {
  const rows: Buffer[] = [];

  for (let y = 0; y < height; y += 1) {
    const row = Buffer.alloc(1 + width * 3, 0);

    for (let x = 0; x < width; x += 1) {
      const red = x < width / 2;
      row[1 + x * 3] = red ? 255 : 0;
      row[1 + x * 3 + 2] = red ? 0 : 255;
    }

    rows.push(row);
  }

  const header = Buffer.alloc(13);
  header.writeUInt32BE(width, 0);
  header.writeUInt32BE(height, 4);
  header[8] = 8;
  header[9] = 2;

  return Buffer.concat([
    Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
    chunk("IHDR", header),
    chunk("IDAT", deflateSync(Buffer.concat(rows))),
    chunk("IEND", Buffer.alloc(0)),
  ]);
};

/** Half a second of sine at `freq` Hz, 8 kHz mono 16-bit WAV. */
const wav = (freq = 440): Buffer => {
  const samples = 4000;
  const data = Buffer.alloc(samples * 2);

  for (let n = 0; n < samples; n += 1) {
    data.writeInt16LE(Math.floor(20_000 * Math.sin((2 * Math.PI * freq * n) / 8000)), n * 2);
  }

  const header = Buffer.alloc(44);
  header.write("RIFF", 0);
  header.writeUInt32LE(36 + data.length, 4);
  header.write("WAVEfmt ", 8);
  header.writeUInt32LE(16, 16);
  header.writeUInt16LE(1, 20);
  header.writeUInt16LE(1, 22);
  header.writeUInt32LE(8000, 24);
  header.writeUInt32LE(16_000, 28);
  header.writeUInt16LE(2, 32);
  header.writeUInt16LE(16, 34);
  header.write("data", 36);
  header.writeUInt32LE(data.length, 40);

  return Buffer.concat([header, data]);
};

const picture = png(64, 40);
const pictureHash = createHash("sha256").update(picture).digest("hex");
const sound = wav();

beforeAll(async () => {
  directory = await mkdtemp(path.join(tmpdir(), "areia-uploads-"));
  outer = await startFakeOuter();
  await buildApp(root);
  app = await createTestApp({ root, vars: { OUTER_URL: outer.url, STUDIO_SECRET: SECRET } });
  base = `http://localhost:${app.url.port}`;
  browser = await chromium.launch({
    args: ["--enable-gpu", "--ignore-gpu-blocklist", "--use-angle=vulkan"],
    channel: "chromium",
  });
}, 240_000);

afterAll(async () => {
  await browser?.close();
  await app?.[Symbol.asyncDispose]();
  await outer?.close();
  await rm(directory, { force: true, recursive: true });
});

const open = async (): Promise<Page> => {
  const context = await browser.newContext({ viewport: { height: 1080, width: 1920 } });
  const tab = await context.newPage();
  await signIn(base, tab);

  return tab;
};

/** Pictures on the blank page. */
const imgsOf = (tab: Page): Promise<number> =>
  tab.evaluate(
    () =>
      String(window.__studio.state().files.get("pages/page.tsx") ?? "").split("<img").length - 1,
  );

/** The board's card holds a live frame or a picture. */
const painted = (tab: Page, id: string): Promise<boolean> =>
  tab.evaluate(
    (board) =>
      document.querySelector(
        `[data-artboard="${board}"] canvas[data-picture], [data-artboard="${board}"] iframe[title]`,
      ) !== null,
    id,
  );

const waitPainted = async (tab: Page, id: string): Promise<void> => {
  await expect.poll(() => painted(tab, id), { timeout: 120_000 }).toBe(true);
};

const note = (tab: Page): Promise<string> => tab.evaluate(() => window.__studio.note());

const run = promisify(execFile);

/** Pixels of a PNG file, through ffmpeg. */
const pixelsOf = async (file: string): Promise<{ data: Buffer; height: number; width: number }> => {
  const probe = await run("ffprobe", [
    "-v",
    "error",
    "-show_entries",
    "stream=width,height",
    "-of",
    "csv=p=0",
    file,
  ]);

  const [width, height] = String(probe.stdout).trim().split(",").map(Number);

  const { stdout } = await run(
    "ffmpeg",
    ["-v", "error", "-i", file, "-f", "rawvideo", "-pix_fmt", "rgba", "-"],
    {
      encoding: "buffer",
      maxBuffer: 512 * 1024 * 1024,
    },
  );

  // SAFETY: encoding buffer makes execFile answer a Buffer; the probe above proved the file decodes.
  return { data: stdout as Buffer, height: height ?? 0, width: width ?? 0 };
};

/** Pixels only the test picture has: pure red and pure blue, never paper. */
const colorsOf = (data: Buffer) => {
  let red = 0;
  let blue = 0;

  for (let offset = 0; offset + 2 < data.length; offset += 4) {
    const r = data[offset] ?? 0;
    const g = data[offset + 1] ?? 0;
    const b = data[offset + 2] ?? 0;

    if (r > 200 && g < 60 && b < 60) {
      red += 1;
    } else if (b > 200 && g < 60 && r < 60) {
      blue += 1;
    }
  }

  return { blue, red };
};

/**
 * The picture's colors on screen: a screenshot sees the composed page, so
 * live frames (which the document may not read) paint too.
 */
const shotColors = async (tab: Page, id: string): Promise<{ blue: number; red: number }> => {
  const box = await tab.evaluate((board) => {
    const card = document.querySelector(`[data-artboard="${board}"]`);

    if (!card) {
      throw new Error("no card");
    }

    card.scrollIntoView({ block: "center", inline: "center" });
    const rect = card.getBoundingClientRect();

    return { height: rect.height, width: rect.width, x: rect.x, y: rect.y };
  }, id);

  const file = path.join(
    directory,
    `shot-${Date.now()}-${Math.floor(Math.random() * 100_000)}.png`,
  );

  await tab.screenshot({ clip: box, path: file });

  try {
    const { data } = await pixelsOf(file);

    return colorsOf(data);
  } finally {
    await rm(file, { force: true });
  }
};

/** The blank page shows the test picture on screen, or no longer does. */
const waitPicture = async (tab: Page, shown: boolean): Promise<void> => {
  await waitPainted(tab, "page");
  await expect
    .poll(
      async () => {
        const { blue, red } = await shotColors(tab, "page");

        return blue > 100 && red > 100;
      },
      { interval: 500, timeout: 30_000 },
    )
    .toBe(shown);
};

/** Blank starts with one empty page: look at it and select its board. */
const freshBoard = async (tab: Page, project: string, id: string): Promise<void> => {
  await tab.goto(`${base}/p/${project}?flat=1`, { waitUntil: "load" });
  await tab.waitForFunction(() => window.__studio?.quiescent !== undefined);
  await tab.evaluate((board) => window.__studio.select(board), id);
};

/** The picker answering with `file`. */
const choose = async (
  tab: Page,
  button: string,
  file: { buffer: Buffer; mime: string; name: string },
): Promise<void> => {
  const [picker] = await Promise.all([
    tab.waitForEvent("filechooser"),
    tab.getByRole("button", { name: button }).first().click(),
  ]);

  await picker.setFiles({ buffer: file.buffer, mimeType: file.mime, name: file.name });
};

const RED = { buffer: picture, mime: "image/png", name: "redblue.png" };

test("the chooser uploads a picture that holds its pixels, undoing and redoing in one step", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-chooser-${Date.now().toString(36)}`);
  await freshBoard(tab, project, "page");

  await choose(tab, "Insert picture", RED);
  await waitPicture(tab, true);

  // The layers name the file without its hash suffix.
  await expect.poll(() => tab.locator("[data-layers]").getByText("redblue.png").count()).toBe(1);

  const line = `media/redblue-${pictureHash.slice(0, 8)}.png`;
  await expect
    .poll(() => tab.evaluate((file) => window.__studio.state().files.has(file), line))
    .toBe(true);
  expect(await tab.evaluate((file) => window.__studio.state().files.get(file), line)).toContain(
    pictureHash,
  );

  // One undo takes the element and its file; one redo brings both back.
  expect(await tab.evaluate(() => window.__studio.undo())).toBe(true);
  await expect
    .poll(() => tab.evaluate((file) => window.__studio.state().files.has(file), line))
    .toBe(false);
  await waitPicture(tab, false);
  expect(await tab.evaluate(() => window.__studio.redo())).toBe(true);
  await waitPicture(tab, true);
  await tab.close();
}, 180_000);

test("the same bytes twice are the same file", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-dedupe-${Date.now().toString(36)}`);
  await freshBoard(tab, project, "page");

  await choose(tab, "Insert picture", RED);
  await waitPainted(tab, "page");
  await expect
    .poll(() =>
      tab.evaluate(
        () =>
          [...window.__studio.state().files.keys()].filter((file) => file.startsWith("media/"))
            .length,
      ),
    )
    .toBe(1);
  await expect.poll(() => imgsOf(tab)).toBeGreaterThan(0);

  await choose(tab, "Insert picture", RED);
  await expect
    .poll(() =>
      tab.evaluate(
        () =>
          [...window.__studio.state().files.keys()].filter((file) => file.startsWith("media/"))
            .length,
      ),
    )
    .toBe(1);
  expect(await note(tab)).toBe("");
  await tab.close();
}, 180_000);

test("dropped and pasted pictures land on the board", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-ways-${Date.now().toString(36)}`);
  await freshBoard(tab, project, "page");
  await waitPainted(tab, "page");

  // A drop onto the card, as the operating system would deliver it.
  await tab.evaluate(
    (args) => {
      const card = document.querySelector(`[data-artboard="${args.board}"]`);

      if (!card) {
        throw new Error("no card");
      }

      const transfer = new DataTransfer();
      transfer.items.add(new File([new Uint8Array(args.bytes)], args.name, { type: "image/png" }));
      card.dispatchEvent(new DragEvent("drop", { bubbles: true, dataTransfer: transfer }));
    },
    { board: "page", bytes: [...picture], name: "redblue.png" },
  );
  await waitPainted(tab, "page");
  await expect
    .poll(() => tab.evaluate(() => window.__studio.state().files.size))
    .toBeGreaterThan(1);
  await expect.poll(() => imgsOf(tab)).toBe(1);

  // A paste onto the page: the clipboard holds a second picture.
  const green = png(32, 20);
  await tab.evaluate(
    (bytes) => {
      const transfer = new DataTransfer();
      transfer.items.add(new File([new Uint8Array(bytes)], "green.png", { type: "image/png" }));
      window.dispatchEvent(new ClipboardEvent("paste", { bubbles: true, clipboardData: transfer }));
    },
    [...green],
  );
  await expect
    .poll(() =>
      tab.evaluate(
        () =>
          [...window.__studio.state().files.keys()].filter((file) => file.startsWith("media/"))
            .length,
      ),
    )
    .toBe(2);
  await tab.close();
}, 180_000);

test("Replace swaps the file in one undo step", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-replace-${Date.now().toString(36)}`);
  await freshBoard(tab, project, "page");

  await choose(tab, "Insert picture", RED);
  await waitPainted(tab, "page");

  const first = `media/redblue-${pictureHash.slice(0, 8)}.png`;
  await expect
    .poll(() => tab.evaluate((file) => window.__studio.state().files.has(file), first))
    .toBe(true);

  // A second, different picture lands beside the first.
  const green = png(32, 20);
  const greenHash = createHash("sha256").update(green).digest("hex");
  await expect.poll(() => imgsOf(tab)).toBe(1);
  await choose(tab, "Insert picture", { buffer: green, mime: "image/png", name: "green.png" });
  await expect.poll(() => imgsOf(tab)).toBe(2);

  const other = png(16, 16);
  const otherHash = createHash("sha256").update(other).digest("hex");
  const greenFile = `media/green-${greenHash.slice(0, 8)}.png`;
  await expect
    .poll(() => tab.evaluate((file) => window.__studio.state().files.has(file), greenFile))
    .toBe(true);

  const [picker] = await Promise.all([
    tab.waitForEvent("filechooser"),
    tab.getByRole("button", { name: "Replace" }).click(),
  ]);

  await picker.setFiles({ buffer: other, mimeType: "image/png", name: "other.png" });

  const second = `media/other-${otherHash.slice(0, 8)}.png`;
  await expect
    .poll(() => tab.evaluate((file) => window.__studio.state().files.has(file), second))
    .toBe(true);

  // The replaced picture stays selected.
  await tab.getByRole("heading", { name: "other.png" }).waitFor();

  // The old file leaves when nothing else imports it; the first stays.
  await expect
    .poll(() => tab.evaluate((file) => window.__studio.state().files.has(file), greenFile))
    .toBe(false);
  expect(await tab.evaluate((file) => window.__studio.state().files.has(file), first)).toBe(true);

  // One undo brings the old picture back and drops the new file.
  expect(await tab.evaluate(() => window.__studio.undo())).toBe(true);
  await expect
    .poll(() => tab.evaluate((file) => window.__studio.state().files.has(file), greenFile))
    .toBe(true);
  expect(await tab.evaluate((file) => window.__studio.state().files.has(file), second)).toBe(false);
  expect(await tab.evaluate(() => window.__studio.redo())).toBe(true);
  await expect
    .poll(() => tab.evaluate((file) => window.__studio.state().files.has(file), second))
    .toBe(true);
  await tab.close();
}, 180_000);

/** Hold every media PUT until the test says go: the upload waits while the test types elsewhere. */
const holdPut = async (tab: Page): Promise<() => void> => {
  const gate = Promise.withResolvers<undefined>();

  await tab.route("**/studio/projects/*/media/*", async (route) => {
    if (route.request().method() === "PUT") {
      await gate.promise;
    }

    await route.continue();
  });

  return () => gate.resolve(undefined);
};

const pageCode = (tab: Page): Promise<string> =>
  tab.evaluate((file) => String(window.__studio.state().files.get(file) ?? ""), "pages/page.tsx");

/** A heading through the insert menu and the text overlay, as a person would type it. */
const heading = async (tab: Page, words: string): Promise<void> => {
  await tab.getByRole("button", { exact: true, name: "Insert heading" }).click();
  await expect.poll(() => tab.locator("[data-text-overlay]").count(), { timeout: 60_000 }).toBe(1);
  await tab.keyboard.type(words);
  await tab.keyboard.press("Enter");
  await expect.poll(() => pageCode(tab), { timeout: 30_000 }).toContain(`>${words}<`);
};

test("a drop lands on the card it hits, not the selected board", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-drop-board-${Date.now().toString(36)}`);
  await freshBoard(tab, project, "page");

  // A second page beside the first; the first stays selected.
  await tab.getByRole("button", { name: "Artboard" }).click();
  await tab.getByRole("menuitem", { name: /^Page/u }).click();
  await expect
    .poll(() => tab.evaluate(() => window.__studio.state().manifest.artboards.length))
    .toBe(2);

  const boards = await tab.evaluate(() => window.__studio.state().manifest.artboards);
  const other = boards.find((board) => board.id !== "page");

  if (other === undefined) {
    throw new Error("no second board");
  }

  await tab.evaluate((board) => window.__studio.select(board), "page");

  await tab.evaluate(
    (args) => {
      const card = document.querySelector(`[data-artboard="${args.board}"]`);

      if (!card) {
        throw new Error("no card");
      }

      const transfer = new DataTransfer();
      transfer.items.add(new File([new Uint8Array(args.bytes)], args.name, { type: "image/png" }));
      card.dispatchEvent(new DragEvent("drop", { bubbles: true, dataTransfer: transfer }));
    },
    { board: other.id, bytes: [...picture], name: "redblue.png" },
  );

  // The picture lands in the second board's file; the selected board stays empty.
  await expect
    .poll(
      () =>
        tab.evaluate(
          (file) => String(window.__studio.state().files.get(file) ?? "").split("<img").length - 1,
          other.file,
        ),
      { timeout: 120_000 },
    )
    .toBe(1);
  expect(await pageCode(tab)).not.toContain("<img");
  await tab.close();
}, 240_000);

test("typing while a picture uploads keeps both, in order", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-typing-${Date.now().toString(36)}`);
  await freshBoard(tab, project, "page");
  await heading(tab, "Racing boats");

  // The bytes hang in the air while a second heading is typed underneath.
  const release = await holdPut(tab);
  await choose(tab, "Insert picture", RED);
  await heading(tab, "Second start");
  release();

  await expect.poll(() => imgsOf(tab), { timeout: 120_000 }).toBe(1);
  const code = await pageCode(tab);
  expect(code).toContain(">Racing boats<");
  expect(code.indexOf(">Second start<")).toBeLessThan(code.indexOf("<img"));
  await tab.close();
}, 240_000);

test("a heading added elsewhere during Replace stays above the new file", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-replace-above-${Date.now().toString(36)}`);
  await freshBoard(tab, project, "page");

  await choose(tab, "Insert picture", RED);
  await waitPainted(tab, "page");
  const green = png(32, 20);
  await choose(tab, "Insert picture", { buffer: green, mime: "image/png", name: "green.png" });
  await expect.poll(() => imgsOf(tab)).toBe(2);

  const other = await open();
  await other.goto(`${base}/p/${project}?flat=1`, { waitUntil: "load" });
  await other.waitForFunction(() => window.__studio?.quiescent !== undefined);

  // The new bytes wait while the other tab slides a heading between the pictures.
  const release = await holdPut(tab);

  const [picker] = await Promise.all([
    tab.waitForEvent("filechooser"),
    tab.getByRole("button", { name: "Replace" }).click(),
  ]);

  await picker.setFiles({ buffer: png(16, 16), mimeType: "image/png", name: "other.png" });

  await other.locator('[data-layers] [role="treeitem"][data-row="img"]').nth(0).click();
  await heading(other, "Between the pictures");
  await expect.poll(() => pageCode(tab), { timeout: 30_000 }).toContain(">Between the pictures<");
  release();

  const otherHash = createHash("sha256").update(png(16, 16)).digest("hex");
  const second = `media/other-${otherHash.slice(0, 8)}.png`;
  await expect
    .poll(() => tab.evaluate((file) => window.__studio.state().files.has(file), second), {
      timeout: 120_000,
    })
    .toBe(true);
  expect(await note(tab)).toBe("");

  const code = await pageCode(tab);
  const firstImg = code.indexOf("<img");
  const midway = code.indexOf(">Between the pictures<");
  const secondImg = code.indexOf("<img", firstImg + 1);
  expect(firstImg).toBeGreaterThan(-1);
  expect(midway).toBeGreaterThan(firstImg);
  expect(secondImg).toBeGreaterThan(midway);
  expect(code.slice(firstImg, firstImg + 120)).toContain("redblue_");
  expect(code.slice(secondImg, secondImg + 120)).toContain("other");
  await tab.close();
  await other.close();
}, 240_000);

test("deleting the picture during Replace says it is gone", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-replace-gone-${Date.now().toString(36)}`);
  await freshBoard(tab, project, "page");

  await choose(tab, "Insert picture", RED);
  await waitPainted(tab, "page");
  await expect.poll(() => imgsOf(tab)).toBe(1);

  const other = await open();
  await other.goto(`${base}/p/${project}?flat=1`, { waitUntil: "load" });
  await other.waitForFunction(() => window.__studio?.quiescent !== undefined);

  const release = await holdPut(tab);

  const [picker] = await Promise.all([
    tab.waitForEvent("filechooser"),
    tab.getByRole("button", { name: "Replace" }).click(),
  ]);

  await picker.setFiles({ buffer: png(16, 16), mimeType: "image/png", name: "other.png" });

  // The other tab deletes the picture while its new file is still flying.
  await other.locator('[data-layers] [role="treeitem"][data-row="img"]').nth(0).click();
  await other.keyboard.press("Delete");
  await expect.poll(() => pageCode(tab), { timeout: 30_000 }).not.toContain("<img");
  release();

  await expect
    .poll(() => note(tab), { timeout: 60_000 })
    .toContain("The picture was removed while its file was uploading.");
  const otherHash = createHash("sha256").update(png(16, 16)).digest("hex");
  expect(
    await tab.evaluate(
      (file) => window.__studio.state().files.has(file),
      `media/other-${otherHash.slice(0, 8)}.png`,
    ),
  ).toBe(false);
  await tab.close();
  await other.close();
}, 240_000);

test("Replace swaps a renamed sound's file", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-sound-replace-${Date.now().toString(36)}`);
  await freshBoard(tab, project, "page");

  await tab.getByRole("button", { name: "More elements" }).click();
  const item = tab.getByRole("menuitem", { name: "Sound" });
  await item.waitFor();
  const [picker] = await Promise.all([tab.waitForEvent("filechooser"), item.click()]);
  await picker.setFiles({ buffer: sound, mimeType: "audio/wav", name: "tone.wav" });

  const toneHash = createHash("sha256").update(sound).digest("hex");
  const first = `media/tone-${toneHash.slice(0, 8)}.wav`;
  await expect
    .poll(() => tab.evaluate((file) => window.__studio.state().files.has(file), first), {
      timeout: 120_000,
    })
    .toBe(true);

  // The menu names the import per session; the layers still show the file,
  // and the panel still offers Replace.
  await expect.poll(() => pageCode(tab), { timeout: 30_000 }).toContain("<Audio_");
  await expect
    .poll(() => tab.locator("[data-layers]").getByText("tone.wav").count(), { timeout: 60_000 })
    .toBe(1);
  await expect
    .poll(() => tab.getByRole("button", { name: "Replace…" }).count(), { timeout: 30_000 })
    .toBe(1);

  const second = wav(660);
  const secondHash = createHash("sha256").update(second).digest("hex");

  const [swap] = await Promise.all([
    tab.waitForEvent("filechooser"),
    tab.getByRole("button", { name: "Replace…" }).click(),
  ]);

  await swap.setFiles({ buffer: second, mimeType: "audio/wav", name: "lower.wav" });

  const next = `media/lower-${secondHash.slice(0, 8)}.wav`;
  await expect
    .poll(() => tab.evaluate((file) => window.__studio.state().files.has(file), next), {
      timeout: 120_000,
    })
    .toBe(true);
  await expect
    .poll(() => tab.evaluate((file) => window.__studio.state().files.has(file), first), {
      timeout: 60_000,
    })
    .toBe(false);
  expect(await pageCode(tab)).toContain("<Audio_");
  expect(await pageCode(tab)).toContain(`lower-${secondHash.slice(0, 8)}`);
  expect(await tab.evaluate(() => window.__studio.undo())).toBe(true);
  await expect
    .poll(() => tab.evaluate((file) => window.__studio.state().files.has(file), first))
    .toBe(true);
  await tab.close();
}, 240_000);

test("alt text round-trips through undo", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-alt-${Date.now().toString(36)}`);
  await freshBoard(tab, project, "page");

  await choose(tab, "Insert picture", RED);
  await waitPainted(tab, "page");
  await expect
    .poll(() =>
      tab.evaluate(
        () =>
          [...window.__studio.state().files.keys()].filter((file) => file.startsWith("media/"))
            .length,
      ),
    )
    .toBe(1);
  await expect.poll(() => imgsOf(tab)).toBe(1);

  const field = tab.getByLabel("Description");
  await field.click();
  await tab.keyboard.type("A red and blue square");
  await tab.keyboard.press("Tab");
  await expect
    .poll(() =>
      tab.evaluate(
        (file) =>
          String(window.__studio.state().files.get(file) ?? "").includes("A red and blue square"),
        "pages/page.tsx",
      ),
    )
    .toBe(true);

  expect(await tab.evaluate(() => window.__studio.undo())).toBe(true);
  await expect
    .poll(() =>
      tab.evaluate(
        (file) =>
          String(window.__studio.state().files.get(file) ?? "").includes("A red and blue square"),
        "pages/page.tsx",
      ),
    )
    .toBe(false);
  expect(await tab.evaluate(() => window.__studio.redo())).toBe(true);
  await expect
    .poll(() =>
      tab.evaluate(
        (file) =>
          String(window.__studio.state().files.get(file) ?? "").includes("A red and blue square"),
        "pages/page.tsx",
      ),
    )
    .toBe(true);
  await tab.close();
}, 180_000);

test("a second tab sees the picture live, and reload keeps it", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-live-${Date.now().toString(36)}`);
  await freshBoard(tab, project, "page");

  const second = await open();
  await second.goto(`${base}/p/${project}?flat=1`, { waitUntil: "load" });
  await second.waitForFunction(() => window.__studio?.quiescent !== undefined);

  await choose(tab, "Insert picture", RED);
  await waitPainted(tab, "page");
  await waitPicture(second, true);

  await tab.reload({ waitUntil: "load" });
  await tab.waitForFunction(() => window.__studio?.quiescent !== undefined);
  await waitPicture(tab, true);
  await tab.close();
  await second.close();
}, 240_000);

test("every refusal names the file and the fix", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-no-${Date.now().toString(36)}`);
  await freshBoard(tab, project, "page");

  const cases: { status: number; text: string }[] = [
    { status: 401, text: "Sign in again to upload pictures and sounds." },
    { status: 403, text: "This project does not accept uploads from here." },
    { status: 404, text: "This project is gone. Reopen it and try again." },
    { status: 409, text: "changed while uploading. Try again." },
    { status: 413, text: "Files hold at most 10 MB." },
    {
      status: 415,
      text: "Studio takes PNG, JPEG, GIF, WebP and AVIF pictures, and MP3, M4A, OGG and WAV sounds.",
    },
    { status: 507, text: "The account is full. Delete files or projects, then try again." },
  ];

  let index = 0;
  await tab.route("**/studio/projects/*/media/*", (route) => {
    const current = cases[index % cases.length] ?? { status: 500, text: "" };

    if (route.request().method() === "PUT") {
      index += 1;
      void route.fulfill({ json: { error: "refused" }, status: current.status });
    } else {
      void route.continue();
    }
  });

  for (const { text } of cases) {
    // oxlint-disable-next-line eslint/no-await-in-loop -- one refusal at a time.
    await choose(tab, "Insert picture", {
      buffer: png(16, 16),
      mime: "image/png",
      name: `no-${text.length}.png`,
    });
    // oxlint-disable-next-line eslint/no-await-in-loop -- the note lands on arrival.
    await expect.poll(() => note(tab), { timeout: 30_000 }).toContain(text);
  }

  // The network dying mid-upload says so.
  await tab.unroute("**/studio/projects/*/media/*");
  await tab.route("**/studio/projects/*/media/*", (route) => {
    if (route.request().method() === "PUT") {
      void route.abort("failed");
    } else {
      void route.continue();
    }
  });
  await choose(tab, "Insert picture", RED);
  await expect
    .poll(() => note(tab), { timeout: 30_000 })
    .toContain("The upload did not reach Studio.");

  // Refused and failed files leave the list; the header sentence says why.
  await expect.poll(() => tab.locator("[data-uploads]").count(), { timeout: 30_000 }).toBe(0);
  await tab.close();
}, 240_000);

test("the PNG holds the uploaded picture", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-png-${Date.now().toString(36)}`);
  await freshBoard(tab, project, "page");

  await choose(tab, "Insert picture", RED);
  await waitPainted(tab, "page");
  await expect.poll(() => imgsOf(tab)).toBe(1);

  await tab.evaluate(() => window.__studio.select("page"));
  await tab.click("[data-export]");
  await tab.locator("select[name=scale]").selectOption("1");

  const [download] = await Promise.all([
    tab.waitForEvent("download", { timeout: 60_000 }),
    tab.getByRole("button", { exact: true, name: "Download PNG" }).click(),
  ]);

  const file = path.join(directory, `export-${Date.now()}.png`);
  await download.saveAs(file);

  try {
    const { data, height, width } = await pixelsOf(file);
    expect([width, height]).toEqual([1440, 1024]);
    const { blue, red } = colorsOf(data);
    expect(red).toBeGreaterThan(100);
    expect(blue).toBeGreaterThan(100);
  } finally {
    await rm(file, { force: true });
  }

  await tab.close();
}, 180_000);

const MOTION = `import * as stylex from "@stylexjs/stylex";
import { Clip } from "areia";

const move = stylex.keyframes({
  from: { transform: "translateX(0px)" },
  to: { transform: "translateX(400px)" },
});

const styles = stylex.create({
  box: {
    animationDuration: "4s",
    animationFillMode: "both",
    animationName: move,
    animationTimingFunction: "linear",
    backgroundColor: "#ff0000",
    height: 100,
    left: 0,
    position: "absolute",
    top: 0,
    width: 100,
  },
  late: { backgroundColor: "#0000ff", height: 100, left: 0, position: "absolute", top: 200, width: 100 },
  root: { height: "100vh", position: "relative" },
});

export default function Motion() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <div {...stylex.attrs(styles.box)} />
      <Clip start={2000}>
        <div {...stylex.attrs(styles.late)} />
      </Clip>
    </div>
  );
}
`;

test("the video carries the uploaded sound", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-video-${Date.now().toString(36)}`, "example");
  await tab.goto(`${base}/p/${project}?flat=1`, { waitUntil: "load" });
  await tab.waitForFunction(() => window.__studio?.quiescent !== undefined);

  // The seed lands after the first sync; write only once it is there.
  await expect
    .poll(() => tab.evaluate(() => window.__studio.state().files.has("motion/countdown.tsx")))
    .toBe(true);

  // The countdown board counts; give it the four-second timeline first.
  const motion = await tab.evaluate((source) => {
    const before = String(window.__studio.state().files.get("motion/countdown.tsx") ?? "");

    return window.__studio.agent([
      { end: before.length, file: "motion/countdown.tsx", insert: source, start: 0 },
    ]);
  }, MOTION);

  expect(motion).toBe(true);
  await expect
    .poll(() =>
      tab.evaluate(() => String(window.__studio.state().files.get("motion/countdown.tsx") ?? "")),
    )
    .toBe(MOTION);

  // The countdown board has a four-second timeline; the sound lands on it.
  await tab.evaluate(() => window.__studio.select("seq-countdown"));
  await tab.getByRole("button", { name: "More elements" }).click();
  const item = tab.getByRole("menuitem", { name: "Sound" });
  await item.waitFor();
  const [picker] = await Promise.all([tab.waitForEvent("filechooser"), item.click()]);
  await picker.setFiles({ buffer: sound, mimeType: "audio/wav", name: "tone.wav" });
  await waitPainted(tab, "seq-countdown");
  await expect
    .poll(() =>
      tab.evaluate(() =>
        String(window.__studio.state().files.get("motion/countdown.tsx") ?? "").includes("<Audio"),
      ),
    )
    .toBe(true);
  await expect
    .poll(() =>
      tab.evaluate(() => String(window.__studio.state().files.get("motion/countdown.tsx") ?? "")),
    )
    .toContain(' from "areia";');

  await tab.click("[data-export]");
  await tab.getByRole("tab", { name: "Video" }).click();

  const [download] = await Promise.all([
    tab.waitForEvent("download", { timeout: 120_000 }),
    tab.getByRole("button", { exact: true, name: "Download MP4" }).click(),
  ]);

  const file = path.join(directory, `export-${Date.now()}.mp4`);
  await download.saveAs(file);

  try {
    const { stdout } = await run("ffprobe", [
      "-v",
      "error",
      "-show_entries",
      "stream=codec_type,codec_name",
      "-of",
      "csv=p=0",
      file,
    ]);

    const streams = String(stdout).trim().split("\n");
    expect(streams).toContain("aac,audio");
    expect(streams).toContain("h264,video");
  } finally {
    await rm(file, { force: true });
  }

  await tab.close();
}, 300_000);

test("the ZIP and the publish carry the exact bytes", async () => {
  const tab = await open();
  const project = await provision(base, tab, `uploads-bytes-${Date.now().toString(36)}`);
  await freshBoard(tab, project, "page");

  await choose(tab, "Insert picture", RED);
  await waitPainted(tab, "page");

  const line = `media/redblue-${pictureHash.slice(0, 8)}.png`;
  await expect
    .poll(() => tab.evaluate((file) => window.__studio.state().files.has(file), line))
    .toBe(true);
  await expect.poll(() => imgsOf(tab)).toBe(1);

  // Before the dialog opens: its first Outer check must hit the fake.
  const published: { files: { base64?: string; content?: string; path: string }[] }[] = [];
  await tab.context().route(`${base}/outer/**`, async (route) => {
    const url = new URL(route.request().url());

    switch (url.pathname) {
      case "/outer/session": {
        await route.fulfill({ status: 204 });

        break;
      }

      case "/outer/connect": {
        await route.fulfill({
          body: '<script>new BroadcastChannel("areia-outer").postMessage("");close()</script>',
          contentType: "text/html",
        });

        break;
      }

      case "/outer/apps": {
        await route.fulfill({ json: { apps: [], email: "me@example.com" } });

        break;
      }

      case "/outer/publish": {
        // SAFETY: the editor sends this app's own publish request.
        published.push(route.request().postDataJSON() as (typeof published)[number]);
        await route.fulfill({ json: null });

        break;
      }

      default: {
        await route.fulfill({ json: { status: "success", url: "https://bytes.outer.now" } });
      }
    }
  });

  await tab.evaluate(() => window.__studio.select("page"));
  await tab.click("[data-export]");
  await tab.getByRole("tab", { name: "Website" }).click();
  const pages = tab.getByRole("list", { name: "Pages" });
  await expect.poll(() => pages.getByRole("listitem").count()).toBeGreaterThan(0);

  const [download] = await Promise.all([
    tab.waitForEvent("download", { timeout: 60_000 }),
    tab.getByRole("button", { exact: true, name: "Download ZIP" }).click(),
  ]);

  const zip = path.join(directory, `site-${Date.now()}.zip`);
  await download.saveAs(zip);

  try {
    const files = unzipSync(new Uint8Array(await readFile(zip)));
    expect(Object.keys(files).filter((key) => key.includes("media"))).toContain(
      `Page/pages/_site/${line}`,
    );
    const entry = files[`Page/pages/_site/${line}`];
    expect(entry).toBeDefined();
    // The site carries the exact bytes the person uploaded.
    expect(
      createHash("sha256")
        .update(Buffer.from(entry ?? []))
        .digest("hex"),
    ).toBe(pictureHash);
  } finally {
    await rm(zip, { force: true });
  }

  // The fake session is already connected: publish straight away.
  const address = tab.locator("input[name=address]");
  await address.waitFor();
  await address.fill("bytes");
  await tab.getByRole("button", { exact: true, name: "Publish" }).click();
  await tab.getByRole("link", { name: "https://bytes.outer.now" }).waitFor();

  const sent = published[0]?.files.find((file) => file.path === `pages/_site/${line}`);
  expect(sent?.base64).toBeDefined();
  expect(
    createHash("sha256")
      .update(Buffer.from(sent?.base64 ?? "", "base64"))
      .digest("hex"),
  ).toBe(pictureHash);
  await tab.close();
}, 300_000);
