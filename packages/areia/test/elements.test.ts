import { readFileSync } from "node:fs";
import path from "node:path";

import { expect, test } from "vite-plus/test";

import type { ProjectFiles } from "../src/project.ts";
import { compileEntries } from "../src/compiler/index.ts";
import { readElements } from "../src/source/elements.ts";
import { parseSource } from "../src/source/parse.ts";
import { readStyle, writeStyle } from "../src/source/style.ts";
import { findText, writeText } from "../src/source/text.ts";
import { readExample } from "./example.ts";

const heroPath = path.join(import.meta.dirname, "../examples/launch/hero.tsx");
const hero = readFileSync(heroPath, "utf-8");

const textOf = (files: ProjectFiles, file: string): string => {
  const source = files.get(file);

  if (source === undefined || source instanceof Uint8Array) {
    throw new Error(`missing text file ${file}`);
  }

  return source;
};

test("lists every host element with its styles in source order", () => {
  const elements = readElements(hero);

  expect(elements.map((element) => element.tag)).toEqual([
    "svg",
    "circle",
    "path",
    "path",
    "path",
    "path",
    "main",
    "div",
    "h1",
    "p",
    "button",
  ]);

  const byTag = (tag: string): string[][] =>
    elements.filter((element) => element.tag === tag).map((element) => element.styles);

  expect(byTag("svg")).toEqual([["styles.island"]]);
  expect(byTag("circle")).toEqual([[]]);
  expect(byTag("path").at(-1)).toEqual(["styles.tide"]);
  expect(elements.find((element) => element.tag === "h1")).toEqual({
    start: hero.indexOf("<h1"),
    styles: ["styles.headline"],
    tag: "h1",
  });
  expect(elements.find((element) => element.tag === "main")).toEqual({
    start: hero.indexOf("<main"),
    styles: ["styles.stage"],
    tag: "main",
  });
});

test("resolves props calls, renames and several arguments", () => {
  const source = `import { attrs, props as ps } from "@stylexjs/stylex";
import * as sx from "@stylexjs/stylex";
export const A = () => (
  <main {...sx.props(styles.a, styles.b)} {...attrs(styles.c)} {...other(styles.d)}>
    <h1 {...ps(styles.e)}>x</h1>
  </main>
);
`;

  expect(readElements(source)).toEqual([
    {
      start: source.indexOf("<main"),
      styles: ["styles.a", "styles.b", "styles.c"],
      tag: "main",
    },
    { start: source.indexOf("<h1"), styles: ["styles.e"], tag: "h1" },
  ]);
});

test("skips non-member arguments and components", () => {
  const source = `import * as stylex from "@stylexjs/stylex";
export const A = () => (
  <Widget {...stylex.attrs(styles.a)}>
    <div {...stylex.attrs(mixed)}>x</div>
  </Widget>
);
`;

  expect(readElements(source)).toEqual([{ start: source.indexOf("<div"), styles: [], tag: "div" }]);
});

test("reads a namespace in order, with the default branch as the value", () => {
  expect(readStyle(hero, "styles.headline")).toEqual([
    { property: "animationDelay", value: "200ms" },
    { property: "animationDuration", value: "700ms" },
    { property: "animationFillMode", value: "both" },
    {
      locked: expect.any(String),
      property: "animationName",
      value: "rise",
    },
    {
      property: "animationTimingFunction",
      value: "cubic-bezier(0.22, 1, 0.36, 1)",
    },
    { property: "fontSize", value: "15vmin" },
    { property: "fontWeight", value: "650" },
    { property: "letterSpacing", value: "-0.045em" },
    { property: "lineHeight", value: "0.98" },
    { property: "margin", value: "0" },
    { property: "maxWidth", value: "7em" },
  ]);
});

test("reads a hover condition through its default branch", () => {
  expect(
    readStyle(hero, "styles.cta").find((entry) => entry.property === "backgroundColor"),
  ).toEqual({ property: "backgroundColor", value: "#0f6278" });
});

const styleSource = `import * as stylex from "@stylexjs/stylex";
const styles = stylex.create({
  box: {
    color: "red",
    count: 650,
    ratio: 0.98,
    quoted: 'single',
    backtick: \`tick\`,
    conditional: { default: "9px", ":hover": "10px" },
    noDefault: { ":hover": "10px" },
    variable: COLOR,
    multi: { default: [1, 2] },
  },
  dynamic: (active: boolean) => ({ color: active ? "red" : "blue" }),
  spread: { ...base, color: "red" },
});
`;

test("lists plain, default and locked style values", () => {
  expect(readStyle(styleSource, "styles.box")).toEqual([
    { property: "color", value: "red" },
    { property: "count", value: "650" },
    { property: "ratio", value: "0.98" },
    { property: "quoted", value: "single" },
    { property: "backtick", value: "tick" },
    { property: "conditional", value: "9px" },
    {
      locked: expect.any(String),
      property: "noDefault",
      value: '{ ":hover": "10px" }',
    },
    {
      locked: expect.any(String),
      property: "variable",
      value: "COLOR",
    },
    {
      locked: expect.any(String),
      property: "multi",
      value: "{ default: [1, 2] }",
    },
  ]);
});

test("a dynamic namespace lists every value locked", () => {
  const values = readStyle(styleSource, "styles.dynamic");

  expect(values.length).toBeGreaterThan(0);
  expect(values.every((entry) => entry.locked !== undefined)).toBe(true);
});

test("a spread namespace lists every value locked", () => {
  const values = readStyle(styleSource, "styles.spread");

  expect(values.every((entry) => entry.locked !== undefined)).toBe(true);
  expect(() => writeStyle(styleSource, "styles.spread", "color", "blue")).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
});

test("a number literal stays a number when the new value is numeric", () => {
  const out = writeStyle(styleSource, "styles.box", "count", "700").source;
  expect(out).toContain("count: 700,");
  expect(out.replace("count: 700,", "count: 650,")).toBe(styleSource);
});

test("a number literal becomes a quoted string otherwise", () => {
  const out = writeStyle(styleSource, "styles.box", "ratio", "auto").source;
  expect(out).toContain('ratio: "auto",');
});

test("strings keep the quote style they were written in", () => {
  expect(writeStyle(styleSource, "styles.box", "quoted", "blue").source).toContain(
    "quoted: 'blue',",
  );
  expect(writeStyle(styleSource, "styles.box", "backtick", "blue").source).toContain(
    "backtick: `blue`,",
  );
});

test("writes only the default branch of a condition", () => {
  const out = writeStyle(styleSource, "styles.box", "conditional", "11px").source;
  expect(out).toContain('{ default: "11px", ":hover": "10px" }');
  expect(out.replace('"11px"', '"9px"')).toBe(styleSource);
});

test("writes a default branch in the real hero file", () => {
  const out = writeStyle(hero, "styles.headline", "fontSize", "12vmin").source;
  expect(out).toContain('[PORTRAIT]: "13vw", default: "12vmin"');
  expect(out.replace('"12vmin"', '"15vmin"')).toBe(hero);
});

test("equal style values return the identical source", () => {
  expect(writeStyle(styleSource, "styles.box", "color", "red").source).toBe(styleSource);
});

test("locked styles and unknown ids throw EDIT_LOCKED", () => {
  expect(() => writeStyle(styleSource, "styles.box", "variable", "blue")).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
  expect(() => writeStyle(styleSource, "styles.box", "missing", "blue")).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
  expect(() => writeStyle(styleSource, "styles.missing", "color", "blue")).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
});

test("rejects values that could escape the literal", () => {
  for (const value of [
    'a"b',
    "a'b",
    "a`b",
    "a\\b",
    "a\nb",
    "a\rb",
    // eslint-disable-next-line no-template-curly-in-string -- the literal `${` is the test data
    "a${b}",
  ]) {
    expect(() => writeStyle(styleSource, "styles.box", "color", value)).toThrow(
      expect.objectContaining({ code: "VALUE_INVALID" }),
    );
  }
});

test("reads plain JSX text with entities decoded", () => {
  const source = `export const A = () => <h1>a &amp; b</h1>;`;
  const files = new Map([["a.tsx", source]]);
  const text = findText(files, "a.tsx", source.indexOf("<h1"));

  expect(text).toEqual(expect.objectContaining({ file: "a.tsx", value: "a & b" }));
  expect(text?.locked).toBeUndefined();
});

test("collapses JSX whitespace across lines", () => {
  const source = `export const A = () => (
  <h1>
    hello
    world
  </h1>
);
`;

  const files = new Map([["a.tsx", source]]);
  const text = findText(files, "a.tsx", source.indexOf("<h1"));

  expect(text).toEqual(expect.objectContaining({ file: "a.tsx", value: "hello world" }));
  expect(text?.locked).toBeUndefined();
});

test("reads a single string literal expression cooked", () => {
  const source = `export const A = () => <h1>{"a\\n&amp;b"}</h1>;`;
  const files = new Map([["a.tsx", source]]);

  expect(findText(files, "a.tsx", source.indexOf("<h1"))?.value).toBe("a\n&amp;b");
});

test("ignores comments between text", () => {
  const source = `export const A = () => <h1>hi {/* c */}</h1>;`;
  const files = new Map([["a.tsx", source]]);

  expect(findText(files, "a.tsx", source.indexOf("<h1"))?.value).toBe("hi ");
});

test("mixed children are locked, empty elements are null", () => {
  const mixed = `export const A = ({ name }: { name: string }) => <h1>hi {name}</h1>;`;
  const empty = `export const A = () => <br />;`;

  expect(findText(new Map([["a.tsx", mixed]]), "a.tsx", mixed.indexOf("<h1"))?.locked).toEqual(
    expect.any(String),
  );
  expect(findText(new Map([["a.tsx", empty]]), "a.tsx", empty.indexOf("<br"))).toBeNull();
  expect(findText(new Map([["a.tsx", empty]]), "a.tsx", 0)).toBeNull();
});

test("follows a destructured prop to the same file", () => {
  const source = `export const Card = ({ title }: { title: string }) => <h2>{title}</h2>;
export const Page = () => <Card title="Hello" />;`;

  const files = new Map([["card.tsx", source]]);
  const text = findText(files, "card.tsx", source.indexOf("<h2"));

  expect(text).toMatchObject({ file: "card.tsx", value: "Hello" });
});

test("follows props.name and renamed imports", () => {
  const card = `export const Card = (props: { title: string }) => <h2>{props.title}</h2>;`;

  const app = `import { Card as C } from "./card.tsx";
export const App = () => <C title="Renamed" />;`;

  const files = new Map([
    ["card.tsx", card],
    ["app.tsx", app],
  ]);

  expect(findText(files, "card.tsx", card.indexOf("<h2"))).toMatchObject({
    file: "app.tsx",
    value: "Renamed",
  });
});

test("follows through two hops", () => {
  const leaf = `export const Leaf = ({ text }: { text: string }) => <span>{text}</span>;`;

  const mid = `import { Leaf } from "./leaf.tsx";
export const Mid = ({ label }: { label: string }) => <div><Leaf text={label} /></div>;`;

  const top = `import { Mid } from "./mid.tsx";
export const Top = () => <Mid label="deep" />;`;

  const files = new Map([
    ["leaf.tsx", leaf],
    ["mid.tsx", mid],
    ["top.tsx", top],
  ]);

  expect(findText(files, "leaf.tsx", leaf.indexOf("<span"))).toMatchObject({
    file: "top.tsx",
    value: "deep",
  });
});

test("locks when usages disagree or vanish", () => {
  const leaf = `export const Leaf = ({ text }: { text: string }) => <span>{text}</span>;`;

  const two = `import { Leaf } from "./leaf.tsx";
export const Top = () => (
  <>
    <Leaf text="one" />
    <Leaf text="two" />
  </>
);`;

  const missing = `import { Leaf } from "./leaf.tsx";
export const Top = () => <Leaf />;`;

  const variable = `import { Leaf } from "./leaf.tsx";
export const Top = ({ label }: { label: string }) => <Leaf text={label} />;`;

  for (const [name, usage] of [
    ["two", two],
    ["missing", missing],
    ["variable", variable],
  ] as const) {
    const files = new Map([
      ["leaf.tsx", leaf],
      ["top.tsx", usage],
    ]);

    const text = findText(files, "leaf.tsx", leaf.indexOf("<span"));

    expect(text?.locked, name).toEqual(expect.any(String));
    expect(() =>
      writeText(
        files,
        text ?? {
          end: 0,
          file: "leaf.tsx",
          place: "code",
          start: 0,
          value: "",
        },
        "x",
      ),
    ).toThrow(expect.objectContaining({ code: "EDIT_LOCKED" }));
  }
});

test("a non-prop expression is locked, not followed", () => {
  const source = `const label = "x";
export const A = () => <h1>{label}</h1>;`;

  const files = new Map([["a.tsx", source]]);
  const text = findText(files, "a.tsx", source.indexOf("<h1"));

  expect(text?.locked).toEqual(expect.any(String));
});

const roundTrip = (place: string, open: string, close: string, value: string): void => {
  const source = `export const A = () => <h1>${open}hi${close}</h1>;`;
  const files = new Map([["a.tsx", source]]);
  const text = findText(files, "a.tsx", source.indexOf("<h1"));

  if (text === null || text.locked !== undefined) {
    throw new Error(`no editable text in ${place}`);
  }

  const { source: out } = writeText(files, text, value);
  const next = new Map([["a.tsx", out]]);
  const again = findText(next, "a.tsx", out.indexOf("<h1"));

  expect(again?.value, place).toBe(value);
  expect(out.slice(0, text.start), place).toBe(source.slice(0, text.start));

  const tail = source.length - text.end;
  expect(out.slice(out.length - tail), place).toBe(source.slice(text.end));
  expect(() => parseSource(out), place).not.toThrow();
};

test("round trips JSX text with markup characters, quotes, emoji and spaces", () => {
  for (const value of [
    "a{b}c",
    "a<b>c&d",
    `say "hi" 'ho'`,
    "🚀 boom 🚀",
    " leading and trailing ",
  ]) {
    roundTrip("jsx", "", "", value);
  }
});

test("a line break in JSX text is kept as a string expression with pre-line", () => {
  const source = "export default () => <h1>hi</h1>;";
  const files = new Map([["a.tsx", source]]);
  const text = findText(files, "a.tsx", source.indexOf("<h1"));

  if (!text) {
    throw new Error("no editable text");
  }

  const { source: out } = writeText(files, text, "one\n  two");
  const next = new Map([["a.tsx", out]]);
  const again = findText(next, "a.tsx", out.indexOf("<h1"));

  expect(again?.value).toBe("one\n  two");
  expect(out).toContain('whiteSpace: "pre-line"');

  const compiled = compileEntries(next, ["a.tsx"]);
  expect(compiled.css).toContain("white-space:pre-line");
});

test("adding a line break forks a shared style instead of leaking whiteSpace", () => {
  const source = `import * as stylex from "@stylexjs/stylex";
const styles = stylex.create({
  title: { fontSize: 32 },
});
export default () => (
  <div>
    <h1 {...stylex.attrs(styles.title)}>First</h1>
    <h1 {...stylex.attrs(styles.title)}>Second</h1>
  </div>
);
`;

  const files = new Map([["a.tsx", source]]);
  const text = findText(files, "a.tsx", source.indexOf("<h1"));

  if (!text) {
    throw new Error("no editable text");
  }

  const { source: out } = writeText(files, text, "Line 1\nLine 2");
  const firstH1 = out.indexOf("<h1");
  const secondH1 = out.indexOf("<h1", firstH1 + 1);
  const elements = readElements(out);

  expect(elements.find((element) => element.start === firstH1)?.styles).not.toEqual([
    "styles.title",
  ]);
  expect(elements.find((element) => element.start === secondH1)?.styles).toEqual(["styles.title"]);
  expect(findText(new Map([["a.tsx", out]]), "a.tsx", firstH1)?.value).toBe("Line 1\nLine 2");
  expect(() => compileEntries(new Map([["a.tsx", out]]), ["a.tsx"])).not.toThrow();
});

test("line breaks in a cross-file component prop work when whiteSpace preserves them, else refuse", () => {
  const heroWithout = `export const Hero = ({ title }: { title: string }) => <h1>{title}</h1>;`;

  const heroWith = `import * as stylex from "@stylexjs/stylex";
const styles = stylex.create({ title: { whiteSpace: "pre-wrap" } });
export const Hero = ({ title }: { title: string }) => <h1 {...stylex.attrs(styles.title)}>{title}</h1>;`;

  const page = `import { Hero } from "./hero.tsx";
export default () => <Hero title="Hello" />;`;

  const withoutFiles = new Map([
    ["hero.tsx", heroWithout],
    ["page.tsx", page],
  ]);

  const lockedText = findText(withoutFiles, "hero.tsx", heroWithout.indexOf("<h1"));

  if (!lockedText) {
    throw new Error("no editable text");
  }

  expect(() => writeText(withoutFiles, lockedText, "Line 1\nLine 2")).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );

  const withFiles = new Map([
    ["hero.tsx", heroWith],
    ["page.tsx", page],
  ]);

  const okText = findText(withFiles, "hero.tsx", heroWith.indexOf("<h1"));

  if (!okText) {
    throw new Error("no editable text");
  }

  const { file, source: out } = writeText(withFiles, okText, "Line 1\nLine 2");
  expect(file).toBe("page.tsx");
  expect(
    findText(
      new Map([
        ["hero.tsx", heroWith],
        ["page.tsx", out],
      ]),
      "hero.tsx",
      heroWith.indexOf("<h1"),
    )?.value,
  ).toBe("Line 1\nLine 2");
});

test("emptied text elements stay editable and containers stay non-text", () => {
  for (const tag of ["h1", "p", "button", "a", "span", "div"] as const) {
    const source = `export default () => <${tag}>Hello</${tag}>;`;
    const files = new Map([["a.tsx", source]]);
    const initial = findText(files, "a.tsx", source.indexOf(`<${tag}`));

    if (!initial) {
      throw new Error(`no editable text on ${tag}`);
    }

    const { source: emptied } = writeText(files, initial, "");
    const emptiedFiles = new Map([["a.tsx", emptied]]);
    const afterEmpty = findText(emptiedFiles, "a.tsx", emptied.indexOf(`<${tag}`));

    expect(afterEmpty?.value, tag).toBe("");
    expect(afterEmpty?.locked, tag).toBeUndefined();

    if (!afterEmpty) {
      throw new Error(`lost text on ${tag}`);
    }

    const { source: refilled } = writeText(emptiedFiles, afterEmpty, "Again");
    expect(
      findText(new Map([["a.tsx", refilled]]), "a.tsx", refilled.indexOf(`<${tag}`))?.value,
      tag,
    ).toBe("Again");
    expect(() => parseSource(refilled), tag).not.toThrow();
  }

  const box = "export default () => <div></div>;";
  expect(findText(new Map([["a.tsx", box]]), "a.tsx", box.indexOf("<div"))).toBeNull();
});

test("text laid out over several lines keeps its indentation", () => {
  const source = `export const A = () => (
  <p>
    One line
    and another.
  </p>
);`;

  const files = new Map([["a.tsx", source]]);
  const text = findText(files, "a.tsx", source.indexOf("<p>"));

  expect(text?.value).toBe("One line and another.");
  expect(text && writeText(files, text, "Short.").source).toBe(
    source.replace("One line\n    and another.", "Short."),
  );
});

test("an entity that cannot be written back locks the text", () => {
  const source = "export const A = () => <p>caf&eacute;</p>;";
  const files = new Map([["a.tsx", source]]);

  expect(findText(files, "a.tsx", source.indexOf("<p>"))?.locked).toBe(
    "contains a special HTML entity",
  );
});

test("round trips attribute strings with entities and newlines", () => {
  const source = `export const Card = ({ title }: { title: string }) => <h2>{title}</h2>;
export const Page = () => <Card title="Hello" />;`;

  const files = new Map([["card.tsx", source]]);
  const text = findText(files, "card.tsx", source.indexOf("<h2"));

  if (text === null || text.locked !== undefined) {
    throw new Error("no editable text");
  }

  for (const value of ['a&b<c>d"e', "line one\nline two", " leading "]) {
    const { source: out } = writeText(files, text, value);

    const again = findText(new Map([["card.tsx", out]]), "card.tsx", out.indexOf("<h2"));

    expect(again?.value, JSON.stringify(value)).toBe(value);
    expect(() => parseSource(out)).not.toThrow();
  }
});

test("round trips JS strings with escapes", () => {
  const source = `export const A = () => <h1>{"hi"}</h1>;`;
  const files = new Map([["a.tsx", source]]);
  const text = findText(files, "a.tsx", source.indexOf("<h1"));

  if (text === null || text.locked !== undefined) {
    throw new Error("no editable text");
  }

  // eslint-disable-next-line no-template-curly-in-string -- the literal `${` is the test data
  for (const value of ['a"b\\c', "a\nb", "a${b}", " leading "]) {
    const { source: out } = writeText(files, text, value);

    const again = findText(new Map([["a.tsx", out]]), "a.tsx", out.indexOf("<h1"));

    expect(again?.value, JSON.stringify(value)).toBe(value);
    expect(() => parseSource(out)).not.toThrow();
  }
});

test("finds the launch h1 text in the composition headline attribute", async () => {
  const files = await readExample("launch");
  const elements = readElements(textOf(files, "hero.tsx"));
  const h1 = elements.find((element) => element.tag === "h1");

  if (h1 === undefined) {
    throw new Error("missing h1");
  }

  const composition = textOf(files, "launch.composition.tsx");
  const text = findText(files, "hero.tsx", h1.start);

  expect(text).toMatchObject({
    file: "launch.composition.tsx",
    value: "One island, three shores",
  });

  if (text === null || text.locked !== undefined) {
    throw new Error("h1 text is not editable");
  }

  const { file, source } = writeText(files, text, "Two harbours, one tide");

  expect(file).toBe("launch.composition.tsx");
  expect(source.replace("Two harbours, one tide", "One island, three shores")).toBe(composition);

  const next = new Map([...files, [file, source]]);
  expect(findText(next, "hero.tsx", h1.start)?.value).toBe("Two harbours, one tide");
});
