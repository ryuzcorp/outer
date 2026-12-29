/**
 * The splices an element edit returns: they make its new source, and leave
 * everything else to whoever is changing it at the same moment.
 */
import { expect, test } from "vite-plus/test";
import * as Y from "yjs";

import { AreiaError } from "../src/runtime/error.ts";
import { applyTextEdits, diffToEdits, textOf } from "../src/live/doc.ts";
import { faultsIn } from "../src/live/merge.ts";
import { wholeValues } from "../src/live/values.ts";
import { lineStartOf, splice } from "../src/source/splice.ts";
import type { SourceChange, SourceEdit } from "../src/source/splice.ts";
import { moveElement } from "../src/source/structure.ts";
import type { Place, StructureEdit } from "../src/source/structure.ts";
import { readTree } from "../src/source/tree.ts";
import { readSample } from "./source-invariants.ts";

const FILE = "pages/landing.tsx";

const landing = readSample().get(FILE) ?? "";

const applied = (source: string, edits: readonly SourceEdit[]): string =>
  splice(
    source,
    edits.map(({ end, insert, start }) => ({ end, start, text: insert })),
  ).source;

const squashed = (text: string): string => text.replaceAll(/\s+/gu, "");

/** Every move on the page that the engine accepts and that changes it. */
const moves = () => {
  const elements = [...readTree(landing).elements.values()];
  const found: { from: (typeof elements)[number]; edit: StructureEdit }[] = [];

  for (const from of elements) {
    for (const to of elements) {
      for (const place of ["before", "after", "inside"] satisfies Place[]) {
        try {
          const edit = moveElement(landing, from.start, to.start, place);

          if (edit.source === landing) {
            expect(edit.edits).toEqual([]);
          } else {
            found.push({ edit, from });
          }
        } catch (error) {
          expect(error).toBeInstanceOf(AreiaError);
        }
      }
    }
  }

  return { elements, found };
};

/** One tab's copy of the page. */
const tab = (base: Uint8Array): Y.Doc => {
  const doc = new Y.Doc();
  Y.applyUpdate(doc, base);

  return doc;
};

const send = (doc: Y.Doc, change: SourceChange | { readonly edits: readonly SourceEdit[] }) => {
  const source = textOf(doc, FILE).toString();

  applyTextEdits(
    doc,
    wholeValues(
      FILE,
      source,
      change.edits.map((edit) => ({ ...edit, file: FILE })),
    ),
  );
};

test("a move cuts the element out and puts it in, and touches nothing else", () => {
  const { found } = moves();
  expect(found.length).toBeGreaterThanOrEqual(90);

  for (const { edit, from } of found) {
    const element = squashed(landing.slice(from.start, from.end));
    expect(applied(landing, edit.edits)).toBe(edit.source);

    for (const { end, insert, start } of edit.edits) {
      expect(["", element]).toContain(squashed(landing.slice(start, end)));
      expect(["", element]).toContain(squashed(insert));

      if (end > start) {
        expect(start).toBeGreaterThanOrEqual(lineStartOf(landing, from.start));
        expect(end).toBeLessThanOrEqual(landing.indexOf("\n", from.end) + 1);
      }
    }
  }
});

test("words changed elsewhere and marks on other elements survive every move", () => {
  const { elements, found } = moves();
  const seed = new Y.Doc();
  textOf(seed, FILE).insert(0, landing);
  const base = Y.encodeStateAsUpdate(seed);
  const words = ["Shipping", "Marit", "fjord regions", "Median"];

  for (const { edit, from } of found) {
    const word = words.find((candidate) => {
      const at = landing.indexOf(candidate);

      return at < from.start || at >= from.end;
    });

    if (word === undefined) {
      throw new Error("no words outside the moved element");
    }

    const mover = tab(base);
    const writer = tab(base);

    const marks = elements
      .filter(({ start }) => start < from.start || start >= from.end)
      .map((element) => ({
        mark: Y.createRelativePositionFromTypeIndex(textOf(writer, FILE), element.start),
        opening: landing.slice(element.start, element.openingElement.end),
      }));

    const at = landing.indexOf(word);
    send(writer, { edits: [{ end: at + word.length, insert: `${word} changed`, start: at }] });
    send(mover, edit);
    Y.applyUpdate(writer, Y.encodeStateAsUpdate(mover));

    const merged = textOf(writer, FILE).toString();
    const expected = edit.source.replace(word, `${word} changed`);
    const landed = readTree(edit.source);
    const moved = landed.elements.get(edit.start ?? -1);
    const parent = moved && landed.parents.get(moved);

    // Into the very text being retyped, either may come first.
    const shared =
      parent?.type === "JSXElement" &&
      parent.children.some(
        (child) =>
          child.type === "JSXText" && edit.source.slice(child.start, child.end).includes(word),
      );

    if (shared) {
      expect(merged).toContain(`${word} changed`);
      expect(faultsIn(merged)).toEqual([]);
      expect(squashed(merged)).toHaveLength(squashed(expected).length);
    } else {
      expect(merged).toBe(expected);
    }

    for (const { mark, opening } of marks) {
      const position = Y.createAbsolutePositionFromRelativePosition(mark, writer);
      expect(merged.slice(position?.index).startsWith(opening), opening).toBe(true);
    }
  }
});

test("a diff that reuses text across lines round-trips through widening", () => {
  // Adding a second import beside one that names the same module: the diff
  // reuses the old line's words, and widening must not slide the pieces
  // apart.
  const before = `import { Clip } from "areia";\n\nexport default function Motion() {\n  return <div />;\n}\n`;
  const after = `import { Clip, Audio as Audio_x } from "areia";\nimport tone_x from "../media/tone.wav";\n\nexport default function Motion() {\n  return <div />;\n}\n`;
  const file = "motion/countdown.tsx";
  const edits = diffToEdits(file, before, after);
  const doc = new Y.Doc();
  const text = new Y.Text(before);
  doc.getMap("files").set(file, text);

  applyTextEdits(
    doc,
    wholeValues(
      file,
      before,
      edits.map((edit) => ({ ...edit })),
    ).map((edit) => ({ ...edit })),
  );

  expect(text.toString()).toBe(after);
});
