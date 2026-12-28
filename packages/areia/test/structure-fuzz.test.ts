import { expect, test } from "vite-plus/test";

import { compileEntries } from "../src/compiler/index.ts";
import { faultsIn } from "../src/live/merge.ts";
import { AreiaError } from "../src/runtime/error.ts";
import { splice } from "../src/source/splice.ts";
import type { SourceEdit } from "../src/source/splice.ts";
import {
  duplicateElement,
  insertElement,
  moveElement,
  readLayers,
  removeElement,
} from "../src/source/structure.ts";
import type { ElementKind, Place, StructureEdit } from "../src/source/structure.ts";
import { setStyles } from "../src/source/styling.ts";
import { expectSound, readSample } from "./source-invariants.ts";

/**
 * A few hundred seeded structure operations on one sample file. Every result
 * parses and compiles, `edits` applied to the source give `source`, and the
 * text outside the edits is byte-equal.
 */
const MODULUS = 2_147_483_647;

/** Deterministic draws from `seed`: Park-Miller without any bitwise ops. */
const seedOf = (seed: number): (() => number) => {
  let state = seed % MODULUS;

  if (state <= 0) {
    state += MODULUS - 1;
  }

  return () => {
    state = ((Math.imul(state, 48_271) % MODULUS) + MODULUS) % MODULUS;

    return state / MODULUS;
  };
};

const KINDS: readonly ElementKind[] = [
  "box",
  "button",
  "circle",
  "column",
  "heading",
  "line",
  "link",
  "row",
  "text",
];

const PLACES: readonly Place[] = ["after", "before", "inside"];

const STYLES: readonly (readonly [string, string | number])[] = [
  ["color", "#123456"],
  ["fontSize", 13],
  ["marginTop", 4],
  ["opacity", 0.5],
  ["padding", 8],
];

/** `edits` applied to `before` give `after`, leaving every gap byte-equal. */
const expectEditsSound = (before: string, edits: readonly SourceEdit[], after: string): void => {
  let newer = 0;
  let prevEnd = 0;

  for (const { end, insert, start } of edits) {
    expect(start).toBeGreaterThanOrEqual(prevEnd);
    expect(end).toBeGreaterThanOrEqual(start);
    expect(before.slice(prevEnd, start)).toBe(after.slice(newer, newer + (start - prevEnd)));

    newer += start - prevEnd + insert.length;
    prevEnd = end;
  }

  expect(before.slice(prevEnd)).toBe(after.slice(newer));
  expect(
    splice(
      before,
      edits.map(({ end, insert, start }) => ({ end, start, text: insert })),
    ).source,
  ).toBe(after);
};

test("seeded structure operations keep the file sound and exactly spliced", () => {
  const file = "pages/pricing.tsx";
  const files = readSample();
  const first = files.get(file) ?? "";
  const draw = seedOf(20_261_228);
  const pick = (count: number): number => Math.floor(draw() * count);

  let source = first;
  let applied = 0;
  let refused = 0;

  for (let step = 0; step < 300; step += 1) {
    const starts = readLayers(source).map((layer) => layer.start);

    if (starts.length === 0) {
      throw new Error("no elements left to edit");
    }

    const target = starts[pick(starts.length)] ?? 0;

    try {
      const kind = pick(6);
      const [property, styleValue] = STYLES[pick(STYLES.length)] ?? ["opacity", 0.5];
      let edit: StructureEdit;

      if (kind === 0) {
        edit = insertElement(
          source,
          KINDS[pick(KINDS.length)] ?? "box",
          target,
          PLACES[pick(3)] ?? "after",
        );
      } else if (kind === 1) {
        edit = moveElement(
          source,
          target,
          starts[pick(starts.length)] ?? 0,
          PLACES[pick(3)] ?? "after",
        );
      } else if (kind === 2) {
        edit = duplicateElement(source, target);
      } else if (kind === 3) {
        edit = removeElement(source, target);
      } else {
        edit = setStyles(source, target, { [property]: styleValue });
      }

      const { edits, source: next } = edit;

      expect(faultsIn(next)).toEqual([]);
      expectEditsSound(source, edits, next);
      expect(() => compileEntries(new Map(files).set(file, next), [file])).not.toThrow();

      source = next;
      applied += 1;
    } catch (error) {
      expect(error).toBeInstanceOf(AreiaError);
      refused += 1;
    }
  }

  expect(applied).toBeGreaterThan(50);
  expect(refused).toBeGreaterThan(0);
  expectSound(new Map(files).set(file, source), file, first, source);
});
