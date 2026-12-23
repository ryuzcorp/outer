/**
 * Strict artboard hostnames, without a browser: the pool match refuses
 * everything it should, and the allocator never shares a live hostname
 * while a wedged one quarantines until every clean name is taken.
 */
import { FRAME_POLICY, isArtboardClass, parseArtboardHost, poolOrigins } from "areia/stage";
import { expect, test } from "vite-plus/test";

import {
  acquireFrameId,
  isArtboardHost,
  poolPressure,
  releaseFrameId,
} from "../editor/studio/artboard.ts";

const LOCAL = ["localhost"];
const PROD = ["outer.now"];

const parse = (host: string): string | null =>
  parseArtboardHost(host, [...LOCAL, ...PROD])?.slot ?? null;

test("pool members match, everything else is refused", () => {
  expect(parse("s01--artboard.localhost")).toBe("s01");
  expect(parse("s32--artboard.localhost")).toBe("s32");
  expect(parse("s01--artboard.localhost:5259")).toBe("s01");
  expect(parse("s07--artboard.outer.now")).toBe("s07");
  expect(parse("s07--artboard.Outer.Now")).toBeNull();

  // Not pool members, however shaped.
  expect(parse("s00--artboard.localhost")).toBeNull();
  expect(parse("s33--artboard.localhost")).toBeNull();
  expect(parse("s1--artboard.localhost")).toBeNull();
  expect(parse("x01--artboard.localhost")).toBeNull();
  expect(parse("forged--artboard.localhost")).toBeNull();
  expect(parse("forged--artboard.outer.now")).toBeNull();
  expect(parse("forged--artboard.evil.com")).toBeNull();

  // Shape tricks: uppercase, trailing and double dots, nesting.
  expect(parse("S01--artboard.localhost")).toBeNull();
  expect(parse("s01--artboard.localhost.")).toBeNull();
  expect(parse("s01--artboard.localhost..")).toBeNull();
  expect(parse("x.s01--artboard.localhost")).toBeNull();
  expect(parse("s01--artboard.foo.localhost")).toBeNull();
  expect(parse("localhost")).toBeNull();
  expect(parse("")).toBeNull();
});

test("the class covers every infix claim, the editor never", () => {
  expect(isArtboardClass("s01--artboard.localhost")).toBe(true);
  expect(isArtboardClass("forged--artboard.outer.now")).toBe(true);
  expect(isArtboardClass("S01--ARTBOARD.localhost")).toBe(true);
  expect(isArtboardClass("localhost")).toBe(false);
  expect(isArtboardClass("studio.outer.now")).toBe(false);
});

test("the frame policy allows no remote source", () => {
  expect(FRAME_POLICY).toContain("img-src data: blob:");
  expect(FRAME_POLICY).toContain("font-src data: blob:");
  expect(FRAME_POLICY).toContain("media-src data: blob:");
  expect(FRAME_POLICY).toContain("connect-src 'none'");
  expect(FRAME_POLICY).not.toContain("https:");
});

test("pool origins list every slot for the embedder", () => {
  const origins = poolOrigins({
    base: "localhost",
    port: "5259",
    scheme: "http",
  });

  expect(origins).toHaveLength(32);
  expect(origins[0]).toBe("http://s01--artboard.localhost:5259");
  expect(origins[31]).toBe("http://s32--artboard.localhost:5259");

  const prod = poolOrigins({ base: "outer.now", scheme: "https" });

  expect(prod[0]).toBe("https://s01--artboard.outer.now");
  expect(prod).toHaveLength(32);
});

test("the allocator never shares a live hostname", () => {
  const first = acquireFrameId();
  const second = acquireFrameId();

  expect(first).not.toBe(second);
  expect(poolPressure().live).toBe(2);

  // A clean release recycles immediately.
  releaseFrameId(first);
  expect(acquireFrameId()).toBe(first);

  // A wedged release quarantines: fresh slots win while any are left.
  releaseFrameId(first, true);
  releaseFrameId(second);
  const next = acquireFrameId();

  expect(next).toBe(second);
  expect(next).not.toBe(first);

  releaseFrameId(next);
  releaseFrameId(first, true);
});

test("quarantine returns only under pressure, oldest first", () => {
  const held: string[] = [];

  for (let index = 0; index < 32; index += 1) {
    held.push(acquireFrameId());
  }

  expect(new Set(held).size).toBe(32);

  const [wedgedOld, wedgedNew, ...rest] = held;

  releaseFrameId(wedgedOld ?? "", true);
  releaseFrameId(wedgedNew ?? "", true);

  for (const slot of rest) {
    releaseFrameId(slot ?? "");
  }

  // Every clean name is taken again before any quarantined one: the first
  // two takes are clean releases, the quarantined pair comes after.
  const takes: string[] = [];

  for (let index = 0; index < 32; index += 1) {
    takes.push(acquireFrameId());
  }

  expect(takes.slice(-2)).toEqual([wedgedOld, wedgedNew]);

  for (const slot of takes) {
    releaseFrameId(slot);
  }

  expect(poolPressure()).toEqual({ live: 0, quarantined: 0 });
});

test("the editor-side match follows the window's own base", () => {
  // SAFETY: the test swaps this one window field and restores it below.
  const windowed = globalThis as { window?: unknown };
  const saved = windowed.window;
  windowed.window = { location: { hostname: "localhost" } };

  try {
    expect(isArtboardHost("s01--artboard.localhost")).toBe(true);
    expect(isArtboardHost("forged--artboard.localhost")).toBe(false);
  } finally {
    windowed.window = saved;
  }
});
