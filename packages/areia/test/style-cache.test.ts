import { expect, test, vi } from "vite-plus/test";

import type * as parse from "../src/source/parse.ts";
import { readStyle } from "../src/source/style.ts";
import { readSample } from "./source-invariants.ts";

const parsed = vi.hoisted(() => ({ count: 0 }));

vi.mock("../src/source/parse.ts", async (importOriginal) => {
  const original = await importOriginal<typeof parse>();

  return {
    ...original,
    parseSource: (source: string) => {
      parsed.count += 1;

      return original.parseSource(source);
    },
  };
});

const about = readSample().get("pages/about.tsx") ?? "";

/** The style ids a screenful of box rows reads, in render order. */
const rows = (): string[] => {
  const ids = ["styles.body", "styles.crew", "styles.person", "styles.p"];

  return Array.from({ length: 30 }, (_, row) => ids[row % ids.length] ?? "");
};

test("thirty box rows on one source cost one parse", () => {
  const before = parsed.count;

  for (const id of rows()) {
    expect(readStyle(about, id).length).toBeGreaterThan(0);
  }

  expect(parsed.count - before).toBe(1);
});

test("another source parses again, and old texts fall out of the cache", () => {
  const before = parsed.count;
  const base = `${about}\n// base\n`;

  expect(readStyle(base, "styles.body").length).toBeGreaterThan(0);
  expect(parsed.count - before).toBe(1);

  const others = Array.from({ length: 8 }, (_, index) => `${base}\n// variant ${index}\n`);

  for (const source of others) {
    expect(readStyle(source, "styles.body").length).toBeGreaterThan(0);
  }

  expect(parsed.count - before).toBe(9);
  expect(readStyle(base, "styles.body").length).toBeGreaterThan(0);
  expect(parsed.count - before).toBe(10);
});
