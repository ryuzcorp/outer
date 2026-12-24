import { expect, test } from "vite-plus/test";

import { ExportError } from "../editor/export/errors.ts";
import { evenSize, fileName, slugOf, soundBytes } from "../editor/export/files.ts";
import { websiteZip } from "../editor/outer/zip.ts";

test("an artboard's name becomes a file name every system takes", () => {
  expect(fileName("Story: night shift", "png", "@2x")).toBe("Story night shift@2x.png");
  expect(fileName('a/b\\c*d?"<e>|f', "mp4")).toBe("a b c d e f.mp4");
  expect(fileName(" .hidden. ", "png")).toBe("hidden.png");
  expect(fileName("///", "png")).toBe("artboard.png");
  expect(fileName("Zażółć gęślą", "png")).toBe("Zażółć gęślą.png");
});

test("a ZIP refuses an address Windows cannot keep as a folder", async () => {
  const page = { file: "a.tsx", name: "Console", path: "/shop/con", x: 0, y: 0 };

  await expect(websiteZip(new Map([["a.tsx", ""]]), [page], "site")).rejects.toThrow(
    '"Console" has the address /shop/con, which Windows cannot keep as a folder.',
  );
});

test("a page name suggests an app address", () => {
  expect(slugOf("Story: night shift")).toBe("story-night-shift");
  expect(slugOf("Zażółć, Ärger!")).toBe("zazo-c-arger");
  expect(slugOf(`${"a".repeat(47)} b`)).toBe("a".repeat(47));
  expect(slugOf("///")).toBe("");
});

test("video sides are even", () => {
  expect([1080, 1081, 1, 0].map(evenSize)).toEqual([1080, 1080, 2, 2]);
});

const bytesOf = (buffer: ArrayBuffer): number[] => [...new Uint8Array(buffer)];

test("a sound is read from the project or from inline data, and nowhere else", () => {
  const files = new Map([["sounds/wave.m4a", new Uint8Array([1, 2, 3])]]);
  const taken = soundBytes("sounds/wave.m4a", files);

  expect(bytesOf(taken)).toEqual([1, 2, 3]);
  // Decoding detaches the buffer it is given; the project's file must stay.
  expect(taken).not.toBe(files.get("sounds/wave.m4a")?.buffer);
  expect(bytesOf(soundBytes("data:audio/wav;base64,BAUG", files))).toEqual([4, 5, 6]);
  expect(bytesOf(soundBytes("data:application/octet-stream;base64,BAUG", files))).toEqual([
    4, 5, 6,
  ]);

  for (const src of [
    "https://evil.test/a.mp3",
    "/tone.wav",
    "//evil.test/a.mp3",
    "blob:https://studio.test/1",
    "data:text/html;base64,BAUG",
    "data:audio/wav,plain",
    "sounds/missing.m4a",
  ]) {
    expect(() => soundBytes(src, files)).toThrow(ExportError);
  }
});
