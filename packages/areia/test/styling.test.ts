import { expect, test } from "vite-plus/test";

import { AreiaError } from "../src/runtime/error.ts";
import { readElements } from "../src/source/elements.ts";
import { readStyle, writeStyle } from "../src/source/style.ts";
import type { StructureEdit } from "../src/source/structure.ts";
import { setStyles } from "../src/source/styling.ts";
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
