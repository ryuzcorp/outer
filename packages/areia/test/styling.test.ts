import { expect, test } from "vite-plus/test";
import * as Y from "yjs";

import { compileEntries } from "../src/compiler/index.ts";
import { applyTextEdits, diffToEdits, textOf } from "../src/live/doc.ts";
import { AreiaError } from "../src/runtime/error.ts";
import { readElements } from "../src/source/elements.ts";
import { parseSource, styleNamespaces } from "../src/source/parse.ts";
import { readStyle, writeStyle } from "../src/source/style.ts";
import { insertElement } from "../src/source/structure.ts";
import type { StructureEdit } from "../src/source/structure.ts";
import { animate, setStyles } from "../src/source/styling.ts";
import { expectSound, readSample } from "./source-invariants.ts";

const sample = readSample();

const at = (source: string, text: string): number => {
  const index = source.indexOf(text);

  if (index === -1) {
    throw new Error(`no ${text} in the source`);
  }

  return index;
};

const refusal = (edit: () => StructureEdit): string => {
  try {
    edit();
  } catch (error) {
    if (error instanceof AreiaError) {
      return `${error.code} ${error.message}`;
    }

    throw error;
  }

  throw new Error("the edit was not refused");
};

test("an element's own style is edited in place", () => {
  const source = `import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  title: {
    color: { default: "#000", ":hover": "#111" },
    fontSize: 20, // keep
  },
});

export default () => <h1 {...stylex.attrs(styles.title)}>x</h1>;
`;

  const edit = setStyles(source, at(source, "<h1"), {
    color: "#f00",
    fontSize: 32,
    fontWeight: 700,
  });

  expect(edit.source).toBe(`import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  title: {
    color: { default: "#f00", ":hover": "#111" },
    fontSize: 32, // keep
    fontWeight: 700,
  },
});

export default () => <h1 {...stylex.attrs(styles.title)}>x</h1>;
`);
  expect(edit.start).toBe(at(edit.source, "<h1"));
  expect(setStyles(edit.source, at(edit.source, "<h1"), { fontSize: 32 }).source).toBe(edit.source);
});

test("a shared style is copied before it changes", () => {
  const source = `import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  item: { color: "#000", margin: 0 },
});

export default () => (
  <ul>
    <li {...stylex.attrs(styles.item)}>a</li>
    <li {...stylex.attrs(styles.item)}>b</li>
  </ul>
);
`;

  const edit = setStyles(source, at(source, "<li"), { color: null, margin: "8px" });

  expect(edit.source).toBe(`import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  item: { color: "#000", margin: 0 },
  item2: { margin: "8px" },
});

export default () => (
  <ul>
    <li {...stylex.attrs(styles.item2)}>a</li>
    <li {...stylex.attrs(styles.item)}>b</li>
  </ul>
);
`);
});

test("an imported style is overridden, and removing its property takes null", () => {
  const source = sample.get("pages/landing.tsx") ?? "";
  const edit = setStyles(source, at(source, "<h1"), { color: null, fontSize: 64 });

  expect(edit.source).toContain("<h1 {...stylex.attrs(h1, styles.h1)}>");
  expect(edit.source).toContain("  h1: {\n    color: null,\n    fontSize: 64,\n  },\n});");
  expectSound(sample, "pages/landing.tsx", source, edit.source);
});

test("an element without a style gets one, in a new stylesheet if needed", () => {
  const source = "export default () => (\n  <p>\n    hi\n  </p>\n);\n";
  const edit = setStyles(source, at(source, "<p>"), { fontSize: 12 });

  expect(edit.source).toBe(`import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  text: {
    fontSize: 12,
  },
});

export default () => (
  <p {...stylex.attrs(styles.text)}>
    hi
  </p>
);
`);
  expect(setStyles(source, at(source, "<p>"), { fontSize: null }).source).toBe(source);
});

test("inline declarations in the way move into the style", () => {
  const source = sample.get("posters/quote.tsx") ?? "";
  const edit = setStyles(source, at(source, "<p "), { fontSize: 40 });
  const paragraph = readElements(edit.source).find((element) => element.tag === "p");

  expect(edit.source).toContain("<p {...stylex.attrs(styles.text)}>SVOLVÆR SJØMAT SAYS</p>");
  expect(readStyle(edit.source, paragraph?.styles[0] ?? "")).toEqual([
    { property: "fontSize", value: "40" },
  ]);

  const landing = `import * as stylex from "@stylexjs/stylex";

export default () => <div style={{ margin: 0, opacity: 0.5 }} />;
`;

  const moved = setStyles(landing, at(landing, "<div"), { marginTop: 8 });

  expect(moved.source).toContain("<div {...stylex.attrs(styles.box)} style={{ opacity: 0.5 }} />");
  expect(moved.source).toContain("box: {\n    margin: 0,\n    marginTop: 8,\n  },");
});

test("what cannot be changed for sure is refused", () => {
  const deploy = sample.get("motion/deploy.tsx") ?? "";
  const fill = at(deploy, "<div\n");

  expect(refusal(() => setStyles(deploy, fill, { animationDelay: "1s" }))).toContain("set in code");
  expect(refusal(() => setStyles(deploy, at(deploy, "<Clip"), { color: "red" }))).toContain(
    "component",
  );
  expect(refusal(() => setStyles(deploy, fill, { color: '"; }' }))).toContain("VALUE_INVALID");
  expect(refusal(() => setStyles(deploy, fill, { width: Number.NaN }))).toContain("VALUE_INVALID");
  expect(refusal(() => setStyles(deploy, fill, { "a b": 1 }))).toContain("VALUE_INVALID");
});

test("refuses CSS values that would break the stylesheet in setStyles and writeStyle", () => {
  const source = `import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  title: { color: "#000" },
});

export default () => <h1 {...stylex.attrs(styles.title)}>x</h1>;
`;

  const badValues = [
    "red /*",
    "a */",
    "rgb(255 0 0",
    "rgb(1))",
    "url(x y",
    "var(--a",
    "[a",
    "a]",
    "([)]",
    "'a",
    '"a',
    "`a",
    "a\\",
    "<!--",
    "-->",
    "a; b",
    "a}",
    "a{",
    "a\nb",
  ];

  for (const value of badValues) {
    expect(
      refusal(() => setStyles(source, at(source, "<h1"), { color: value })),
      value,
    ).toContain("VALUE_INVALID");
    expect(() => writeStyle(source, "styles.title", "color", value), value).toThrow(
      expect.objectContaining({ code: "VALUE_INVALID" }),
    );
  }

  for (const value of [
    "#123456",
    "rgb(255, 0, 0)",
    "calc(100% - 24px)",
    "linear-gradient(150deg, #0f172a, #4f46e5 70%, #0ea5e9)",
    "var(--accent, #0f172a)",
  ]) {
    expect(() => setStyles(source, at(source, "<h1"), { color: value }), value).not.toThrow();
    expect(() => writeStyle(source, "styles.title", "color", value), value).not.toThrow();
  }
});

test("every host element of the sample takes a style that compiles", () => {
  for (const [file, source] of sample) {
    for (const element of readElements(source)) {
      const edit = setStyles(source, element.start, { color: "#123456", paddingTop: 3 });

      expectSound(sample, file, source, edit.source);
      expect(edit.source[edit.start ?? -1]).toBe("<");
    }
  }
});

const mergeConcurrent = (
  base: string,
  editA: (source: string) => string,
  editB: (source: string) => string,
): string => {
  const docA = new Y.Doc();
  textOf(docA, "a.tsx").insert(0, base);
  const docB = new Y.Doc();
  Y.applyUpdate(docB, Y.encodeStateAsUpdate(docA));

  applyTextEdits(docA, diffToEdits("a.tsx", base, editA(base)));
  applyTextEdits(docB, diffToEdits("a.tsx", base, editB(base)));

  const upA = Y.encodeStateAsUpdate(docA);
  const upB = Y.encodeStateAsUpdate(docB);
  Y.applyUpdate(docA, upB);
  Y.applyUpdate(docB, upA);

  const merged = textOf(docA, "a.tsx").toString();
  expect(textOf(docB, "a.tsx").toString()).toBe(merged);

  return merged;
};

const expectNoDuplicateStyleKeys = (source: string): void => {
  const ids = styleNamespaces(source, parseSource(source)).map((entry) => entry.id);

  expect(new Set(ids).size, `duplicate style keys in:\n${source}`).toBe(ids.length);
};

test("concurrent tagged style, insert, animate and first-sheet edits never duplicate keys", () => {
  const landing = sample.get("pages/landing.tsx") ?? "";

  const styled = mergeConcurrent(
    landing,
    (src) => setStyles(src, at(src, "<h1"), { opacity: 0.5 }, { tag: "tab1" }).source,
    (src) => setStyles(src, at(src, "<h1"), { color: "#ff0000" }, { tag: "tab2" }).source,
  );

  expectNoDuplicateStyleKeys(styled);
  expect(styled).toContain("opacity: 0.5");
  expect(styled).toContain('color: "#ff0000"');
  expect(() =>
    compileEntries(new Map([...sample, ["pages/landing.tsx", styled]]), ["pages/landing.tsx"]),
  ).not.toThrow();

  const inserted = mergeConcurrent(
    landing,
    (src) => insertElement(src, "box", at(src, "<section"), "inside", { tag: "tab1" }).source,
    (src) => insertElement(src, "box", at(src, "<section"), "inside", { tag: "tab2" }).source,
  );

  expectNoDuplicateStyleKeys(inserted);
  expect(() =>
    compileEntries(new Map([...sample, ["pages/landing.tsx", inserted]]), ["pages/landing.tsx"]),
  ).not.toThrow();

  const animated = mergeConcurrent(
    landing,
    (src) => animate(src, at(src, "<h1"), "fade", { tag: "tab1" }).source,
    (src) => animate(src, at(src, "<p "), "rise", { tag: "tab2" }).source,
  );

  expectNoDuplicateStyleKeys(animated);
  expect(() =>
    compileEntries(new Map([...sample, ["pages/landing.tsx", animated]]), ["pages/landing.tsx"]),
  ).not.toThrow();

  const bare = "export default () => <div><h1>One</h1><p>Two</p></div>;\n";

  const firstSheet = mergeConcurrent(
    bare,
    (src) => setStyles(src, at(src, "<h1"), { color: "#ff0000" }, { tag: "tab1" }).source,
    (src) => setStyles(src, at(src, "<p>"), { fontSize: 20 }, { tag: "tab2" }).source,
  );

  expectNoDuplicateStyleKeys(firstSheet);
  expect(() => compileEntries(new Map([["a.tsx", firstSheet]]), ["a.tsx"])).not.toThrow();
});

test("a blank value removes the property, and is never written", () => {
  const source = `import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  title: { color: "#000", fontSize: 20 },
});

export default () => <h1 {...stylex.attrs(styles.title)}>x</h1>;
`;

  for (const blank of ["", "  ", "\t"]) {
    expect(setStyles(source, at(source, "<h1"), { color: blank })).toEqual(
      setStyles(source, at(source, "<h1"), { color: null }),
    );
    expect(setStyles(source, at(source, "<h1"), { margin: blank }).source).toBe(source);
    expect(() => writeStyle(source, "styles.title", "color", blank)).toThrow(
      expect.objectContaining({ code: "VALUE_INVALID" }),
    );
  }
});
