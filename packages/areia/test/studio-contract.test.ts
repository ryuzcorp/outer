import { expect, test } from "vite-plus/test";

import { applyChange, parseManifest } from "../src/stage/manifest.ts";
import type { Change } from "../src/stage/manifest.ts";
import { isLive, liveIds } from "../src/stage/scheduler.ts";

const manifest = {
  artboards: [
    { file: "a.tsx", height: 100, id: "a", name: "A", width: 100, x: 0, y: 0 },
    {
      file: "b.tsx",
      height: 100,
      id: "b",
      name: "B",
      width: 100,
      x: 200,
      y: 0,
    },
  ],
  connections: [],
};

test("a manifest parses, and duplicates or bad sizes fail", () => {
  const parsed = parseManifest(manifest);

  expect(parsed.artboards).toHaveLength(2);
  expect(parsed.connections).toEqual([]);

  expect(() =>
    parseManifest({
      artboards: [...manifest.artboards, { ...manifest.artboards[0] }],
      connections: [],
    }),
  ).toThrow(/duplicate/u);

  expect(() => parseManifest({ artboards: [{ id: "a" }] })).toThrow();
  expect(() => parseManifest({ connections: [] })).toThrow();
});

const change = (edits: Change["edits"]): Change => ({
  author: "editor",
  base: 0,
  edits,
  id: "one",
});

test("edits apply back to front, and overlaps refuse the change", () => {
  const files = new Map([["a.tsx", "hello world"]]);

  const next = applyChange(files, change([{ end: 5, file: "a.tsx", insert: "bye", start: 0 }]));

  expect(next.get("a.tsx")).toBe("bye world");

  expect(() =>
    applyChange(
      files,
      change([
        { end: 5, file: "a.tsx", insert: "bye", start: 0 },
        { end: 8, file: "a.tsx", insert: "BYE", start: 3 },
      ]),
    ),
  ).toThrow(/overlapping/u);

  expect(() =>
    applyChange(files, change([{ end: 1, file: "missing.tsx", insert: "x", start: 0 }])),
  ).toThrow(/missing file/u);
});

test("only the selected, hovered, edited and recent artboards run live", () => {
  const live = liveIds({
    budget: 1,
    editing: new Set(["b"]),
    hovered: null,
    recent: ["a", "b"],
    selected: "a",
  });

  expect(live).toContain("a");
  expect(live).toContain("b");
  expect(
    isLive(
      {
        budget: 0,
        editing: new Set(),
        hovered: null,
        recent: [],
        selected: null,
      },
      "a",
    ),
  ).toBe(false);
});
