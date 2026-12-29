/**
 * Unit tests for the media contract: every allowed type sniffs from real
 * minimal bytes, near misses refuse, and lines parse strictly. The
 * sniffed bytes below are the smallest real files of their kind, not
 * bare magic prefixes.
 */
import { expect, test } from "vite-plus/test";

import {
  MAX_MEDIA_BYTES,
  SNIFF_BYTES,
  formatMedia,
  mediaPath,
  mediaTypeOf,
  parseMedia,
  sniffMedia,
} from "../src/live/index.ts";
import type { MediaRef } from "../src/live/index.ts";

const bytesOf = (...values: number[]): Uint8Array => new Uint8Array(values);

/** Zero-padded to what the sniffer reads; every byte still stands. */
const padded = (values: readonly number[]): Uint8Array => {
  const out = new Uint8Array(SNIFF_BYTES);
  out.set(values.slice(0, SNIFF_BYTES));

  return out;
};

/** One minimal file per allowed type: magic, then size, then filler. */
const samples: readonly (readonly [string, Uint8Array])[] = [
  [
    "image/png",
    bytesOf(
      0x89,
      0x50,
      0x4e,
      0x47,
      0x0d,
      0x0a,
      0x1a,
      0x0a,
      0x00,
      0x00,
      0x00,
      0x0d,
      0x49,
      0x48,
      0x44,
      0x52,
    ),
  ],
  ["image/jpeg", bytesOf(0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01)],
  [
    "image/gif",
    bytesOf(0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00),
  ],
  [
    "image/webp",
    bytesOf(0x52, 0x49, 0x46, 0x46, 0x24, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50),
  ],
  [
    "image/avif",
    bytesOf(0x00, 0x00, 0x00, 0x20, 0x66, 0x74, 0x79, 0x70, 0x61, 0x76, 0x69, 0x66, 0x00),
  ],
  [
    "audio/mpeg",
    bytesOf(0x49, 0x44, 0x33, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00),
  ],
  [
    "audio/mpeg",
    bytesOf(0xff, 0xfb, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00),
  ],
  [
    "audio/mp4",
    bytesOf(0x00, 0x00, 0x00, 0x20, 0x66, 0x74, 0x79, 0x70, 0x4d, 0x34, 0x41, 0x20, 0x00),
  ],
  [
    "audio/ogg",
    bytesOf(0x4f, 0x67, 0x67, 0x53, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00),
  ],
  [
    "audio/wav",
    bytesOf(0x52, 0x49, 0x46, 0x46, 0x24, 0x00, 0x00, 0x00, 0x57, 0x41, 0x56, 0x45, 0x66, 0x6d),
  ],
];

test("every allowed type sniffs from its real minimal file", () => {
  for (const [type, bytes] of samples) {
    expect(sniffMedia(padded([...bytes])), type).toBe(type);
  }
});

test("near misses refuse", () => {
  // HTML wearing a picture's name, SVG, and AAC sharing MP3's first byte.
  expect(sniffMedia(padded([0x3c, 0x68, 0x74, 0x6d, 0x6c]))).toBeNull();
  expect(sniffMedia(padded([0x3c, 0x73, 0x76, 0x67]))).toBeNull();
  expect(sniffMedia(padded([0xff, 0xf1]))).toBeNull();
  // MP4 video shares the ftyp box with M4A audio but names another brand.
  expect(
    sniffMedia(padded([0x00, 0x00, 0x00, 0x20, 0x66, 0x74, 0x79, 0x70, 0x69, 0x73, 0x6f, 0x6d])),
  ).toBeNull();
  // A bare GIF magic without its version, and files cut before the magic ends.
  expect(sniffMedia(padded([0x47, 0x49, 0x46, 0x38]))).toBeNull();
  expect(sniffMedia(bytesOf(0x89, 0x50, 0x4e))).toBeNull();
  expect(sniffMedia(new Uint8Array(0))).toBeNull();
});

test("media lines parse strictly", () => {
  const hash = "a".repeat(64);
  const ref: MediaRef = { hash, size: 12, type: "image/png" };
  const line = formatMedia(ref);
  const path = mediaPath("media/photo.png", hash);

  expect(parseMedia(path, line)).toEqual(ref);

  // Exactly one line: nothing before or after it.
  expect(parseMedia(path, `\n${line}`)).toBeNull();
  expect(parseMedia(path, `${line}\n`)).toBeNull();
  expect(parseMedia(path, `${line} `)).toBeNull();
  expect(parseMedia(path, line.replace("\n", ""))).toBeNull();
  // The type must match the path's extension: a .png never names a sound.
  expect(parseMedia(path, line.replace("image/png", "audio/mpeg"))).toBeNull();
  expect(
    parseMedia(mediaPath("media/photo.jpg", hash), line.replace("image/png", "image/avif")),
  ).toBeNull();
  expect(
    parseMedia(mediaPath("media/photo.JPG", hash), line.replace("image/png", "image/jpeg")),
  ).toEqual({
    ...ref,
    type: "image/jpeg",
  });
  // The name must carry the line's hash: a bare stem never stands.
  expect(parseMedia("media/photo.png", line)).toBeNull();
  expect(parseMedia(mediaPath("media/photo.png", "b".repeat(64)), line)).toBeNull();
  expect(parseMedia(mediaPath("media/photo.png", `b${"a".repeat(63)}`), line)).toBeNull();
  // Not media paths, not media lines.
  expect(parseMedia("photo.tsx", line)).toBeNull();
  expect(parseMedia("media/photo", line)).toBeNull();
  expect(parseMedia("media/photo.svg", line)).toBeNull();
  expect(parseMedia(path, "hello\n")).toBeNull();
  // Short, long, uppercase and zero sizes refuse.
  expect(parseMedia(path, line.replace("size=12", "size=0"))).toBeNull();
  expect(parseMedia(path, line.replace("size=12", "size=99"))).toEqual({
    ...ref,
    size: 99,
  });
  expect(parseMedia(path, line.replace(hash, "A".repeat(64)))).toBeNull();
  expect(parseMedia(path, line.replace(hash, "a".repeat(63)))).toBeNull();
  expect(
    parseMedia(path, line.replace("size=12", `size=${String(MAX_MEDIA_BYTES + 1)}`)),
  ).toBeNull();
  expect(parseMedia(path, line.replace("size=12", `size=${String(MAX_MEDIA_BYTES)}`))).toEqual({
    ...ref,
    size: MAX_MEDIA_BYTES,
  });
});

test("media paths carry their hash", () => {
  const hash = `3f2a9c1b${"0".repeat(56)}`;

  expect(mediaPath("assets/logo.png", hash)).toBe("assets/logo-3f2a9c1b.png");
  expect(mediaPath("clip.mp3", hash)).toBe("clip-3f2a9c1b.mp3");
  // An 8-hex suffix already there is replaced, not doubled.
  expect(mediaPath("assets/logo-3f2a9c1b.png", `9d${"1".repeat(62)}`)).toBe(
    "assets/logo-9d111111.png",
  );
  // A longer dash run is a stem, not a suffix: it stays.
  expect(mediaPath("assets/logo-abc.png", hash)).toBe("assets/logo-abc-3f2a9c1b.png");
  // Folders and dots in stems pass through.
  expect(mediaPath("a.b/c.d.png", hash)).toBe("a.b/c.d-3f2a9c1b.png");
});

test("paths name their type, or nothing", () => {
  expect(mediaTypeOf("media/photo.png")).toBe("image/png");
  expect(mediaTypeOf("media/photo.JPG")).toBe("image/jpeg");
  expect(mediaTypeOf("media/photo.jpg")).toBe("image/jpeg");
  expect(mediaTypeOf("media/clip.m4a")).toBe("audio/mp4");
  expect(mediaTypeOf("media/photo.svg")).toBeNull();
  expect(mediaTypeOf("media/photo")).toBeNull();
  expect(mediaTypeOf("photo.tsx")).toBeNull();
  expect(mediaTypeOf("media/photo.PNG/bare")).toBeNull();
});
