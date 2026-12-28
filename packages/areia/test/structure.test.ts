import { expect, test } from "vite-plus/test";

import { AreiaError } from "../src/runtime/error.ts";
import { newArtboardSource } from "../src/source/artboard.ts";
import { diffToEdit } from "../src/live/index.ts";
import { readElements } from "../src/source/elements.ts";
import { readStyle } from "../src/source/style.ts";
import {
  duplicateElement,
  insertElement,
  moveElement,
  readLayers,
  removeElement,
} from "../src/source/structure.ts";
import type { ElementKind, Layer, Place, StructureEdit } from "../src/source/structure.ts";
import { expectSound, random, readSample } from "./source-invariants.ts";

const sample = readSample();

const fileOf = (name: string): string => {
  const source = sample.get(name);

  if (source === undefined) {
    throw new Error(`missing sample ${name}`);
  }

  return source;
};

/** The offset of the first `text` in `source`. */
const at = (source: string, text: string): number => {
  const index = source.indexOf(text);

  if (index === -1) {
    throw new Error(`no ${text} in the source`);
  }

  return index;
};

const lockOf = (edit: () => StructureEdit): string => {
  try {
    edit();
  } catch (error) {
    if (error instanceof AreiaError && error.code === "EDIT_LOCKED") {
      return error.message;
    }

    throw error;
  }

  throw new Error("the edit was not refused");
};

type Outline = readonly [string, ...Outline[]];

const outline = ({ children, label }: Layer): Outline => [label, ...children.map(outline)];

const flatten = (layers: readonly Layer[]): Layer[] =>
  layers.flatMap((layer) => [layer, ...flatten(layer.children)]);

test("layers follow the default export's tree, labelled by their own text", () => {
  const source = fileOf("pages/login.tsx");

  expect(readLayers(source).map(outline)).toEqual([
    [
      "div",
      [
        "div",
        [
          "div",
          ["Welcome back aboard"],
          ["Sign in to see your fleet."],
          [
            "Card",
            ["div", ["Email", ["input"]]],
            ["div", ["Password", ["input"]]],
            ["div", ["Sign in"]],
          ],
        ],
      ],
    ],
  ]);

  const card = flatten(readLayers(source)).find((layer) => layer.tag === "Card");

  expect(card).toMatchObject({ component: true, repeated: false, start: at(source, "<Card>") });
});

test("layers say which elements repeat and why some cannot move", () => {
  const layers = flatten(readLayers(fileOf("motion/deploy.tsx")));

  expect(layers.filter((layer) => layer.repeated).map((layer) => layer.tag)).toEqual([
    "Clip",
    "div",
    "div",
    "div",
  ]);
  expect(layers.find((layer) => layer.tag === "Clip")?.locked).toContain("list");
  expect(layers[0]?.locked).toContain("outermost");
  expect(layers[1]?.locked).toBeUndefined();
});

test("an inserted element gets a style in the file's stylesheet under a free name", () => {
  const source = `import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  heading: { color: "red" },
});

export default function Page() {
  return (
    <div {...stylex.attrs(styles.heading)}>
      <p>hi</p>
    </div>
  );
}
`;

  const edit = insertElement(source, "heading", at(source, "<p>"), "before");

  expect(edit.source).toBe(`import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  heading: { color: "red" },
  heading2: {
    fontSize: 40,
    fontWeight: 700,
    letterSpacing: -0.5,
    lineHeight: 1.15,
    margin: "0 0 16px",
  },
});

export default function Page() {
  return (
    <div {...stylex.attrs(styles.heading)}>
      <h2 {...stylex.attrs(styles.heading2)}>Heading</h2>
      <p>hi</p>
    </div>
  );
}
`);
  expect(edit.start).toBe(at(edit.source, "<h2"));
});

test("a file without StyleX gets the import and a stylesheet, keeping CRLF", () => {
  const source =
    "export default function Page() {\r\n  return (\r\n    <main></main>\r\n  );\r\n}\r\n";

  const edit = insertElement(source, "line", at(source, "<main>"), "inside");

  expect(edit.source).toBe(
    [
      'import * as stylex from "@stylexjs/stylex";',
      "",
      "const styles = stylex.create({",
      "  line: {",
      '    backgroundColor: "#cbd5e1",',
      "    height: 2,",
      '    margin: "16px 0",',
      '    width: "100%",',
      "  },",
      "});",
      "",
      "export default function Page() {",
      "  return (",
      "    <main>",
      "      <div {...stylex.attrs(styles.line)} />",
      "    </main>",
      "  );",
      "}",
      "",
    ].join("\r\n"),
  );
  expectSound(sample, "new.tsx", source, edit.source);
});

test("new names do not collide with the file's own", () => {
  const source = `const styles = "taken";
export default function Page() {
  return <div>{styles}</div>;
}
`;

  const edit = insertElement(source, "box", at(source, "<div>"), "inside");

  expect(edit.source).toContain("const styles2 = stylex.create({");
  expect(edit.source).toContain("<div {...stylex.attrs(styles2.box)} />");
  expectSound(sample, "new.tsx", source, edit.source);
});

test("beside the outermost element means inside it", () => {
  const source = fileOf("posters/quote.tsx");
  const root = at(source, "<div");
  const first = insertElement(source, "text", root, "before");
  const last = insertElement(source, "text", root, "after");

  expect(readLayers(first.source)[0]?.children[0]?.start).toBe(first.start);
  expect(readLayers(last.source)[0]?.children.at(-1)?.start).toBe(last.start);
  expectSound(sample, "posters/quote.tsx", source, first.source);
});

test("insert refuses places that would not show the element", () => {
  const login = fileOf("pages/login.tsx");
  const landing = fileOf("pages/landing.tsx");
  const deploy = fileOf("motion/deploy.tsx");

  expect(lockOf(() => insertElement(login, "box", at(login, "<input"), "inside"))).toContain(
    "cannot hold",
  );
  expect(lockOf(() => insertElement(landing, "box", at(landing, "<p "), "inside"))).toContain(
    "text only",
  );
  expect(lockOf(() => insertElement(landing, "box", at(landing, "<Nav />"), "inside"))).toContain(
    "does not show",
  );
  expect(lockOf(() => insertElement(deploy, "box", at(deploy, "<Clip"), "after"))).toContain(
    "list",
  );

  const conditional = `export default ({ on }) => <div>{on && <span>on</span>}</div>;\n`;

  expect(
    lockOf(() => insertElement(conditional, "text", at(conditional, "<span>"), "after")),
  ).toContain("condition");
});

test("move refuses what would corrupt the file", () => {
  const deploy = fileOf("motion/deploy.tsx");
  const landing = fileOf("pages/landing.tsx");
  const title = at(deploy, "<div style={{ fontSize: 44 }}>");
  const step = at(deploy, "<div style={{ fontSize: 28");

  expect(lockOf(() => moveElement(deploy, step, title, "after"))).toContain("same component");
  expect(lockOf(() => moveElement(deploy, title, step, "after"))).toContain("same component");

  const hero = at(landing, "<section");

  expect(lockOf(() => moveElement(landing, hero, at(landing, "<h1"), "after"))).toContain(
    "inside itself",
  );
  expect(lockOf(() => moveElement(landing, hero, hero, "inside"))).toContain("inside itself");
  expect(lockOf(() => moveElement(landing, at(landing, "<span>Vy"), 1, "inside"))).toContain(
    "no longer",
  );

  const twice = `const A = () => <div><b>a</b></div>;
export default () => <div><i>i</i>{true && <p>p</p>}</div>;
`;

  expect(lockOf(() => moveElement(twice, at(twice, "<b>"), at(twice, "<i>"), "after"))).toContain(
    "same component",
  );
  expect(lockOf(() => moveElement(twice, at(twice, "<p>"), at(twice, "<i>"), "after"))).toContain(
    "condition",
  );
});

test("a moved element keeps its key, indentation and line endings", () => {
  const source = [
    "export default () => (",
    "  <div>",
    "    <ul>",
    '      <li key="a">',
    "        one",
    "      </li>",
    "    </ul>",
    "    <ol></ol>",
    "  </div>",
    ");",
    "",
  ].join("\r\n");

  const edit = moveElement(source, at(source, "<li"), at(source, "<ol"), "inside");

  expect(edit.source).toBe(
    [
      "export default () => (",
      "  <div>",
      "    <ul>",
      "    </ul>",
      "    <ol>",
      '      <li key="a">',
      "        one",
      "      </li>",
      "    </ol>",
      "  </div>",
      ");",
      "",
    ].join("\r\n"),
  );
  expect(edit.start).toBe(at(edit.source, "<li"));
});

test("moving an element where it already is changes nothing", () => {
  const source = fileOf("pages/landing.tsx");
  const logos = at(source, "<div {...stylex.attrs(styles.logos)}");
  const row = at(source, "<div {...stylex.attrs(row)}");
  const hero = at(source, "<section");

  expect(moveElement(source, logos, row, "after")).toEqual({ edits: [], source, start: logos });
  expect(moveElement(source, logos, hero, "inside")).toEqual({ edits: [], source, start: logos });
  expect(moveElement(source, row, logos, "before")).toEqual({ edits: [], source, start: row });
});

test("a copy gets styles of its own", () => {
  const source = `import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  card: { padding: 8 },
  title: { fontSize: 20 },
});

export default () => (
  <div>
    <div key="one" {...stylex.attrs(styles.card)}>
      <h3 {...stylex.attrs(styles.title)}>Title</h3>
    </div>
  </div>
);
`;

  const edit = duplicateElement(source, at(source, "<div key"));

  expect(edit.source).toBe(`import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  card: { padding: 8 },
  title: { fontSize: 20 },
  card2: { padding: 8 },
  title2: { fontSize: 20 },
});

export default () => (
  <div>
    <div key="one" {...stylex.attrs(styles.card)}>
      <h3 {...stylex.attrs(styles.title)}>Title</h3>
    </div>
    <div key="one-copy" {...stylex.attrs(styles.card2)}>
      <h3 {...stylex.attrs(styles.title2)}>Title</h3>
    </div>
  </div>
);
`);
  expect(edit.start).toBe(at(edit.source, '<div key="one-copy"'));
});

test("removing an element drops the styles, keyframes and imports only it used", () => {
  const source = `import * as stylex from "@stylexjs/stylex";
import { Clip } from "areia";

import { Badge, Card } from "../ui.tsx";

const spin = stylex.keyframes({
  to: { rotate: "1turn" },
});

const styles = stylex.create({
  root: { padding: 8 },
  spinner: { animationName: spin },
});

export default () => (
  <div {...stylex.attrs(styles.root)}>
    <Clip start={0}>
      <Badge>new</Badge>
      <div {...stylex.attrs(styles.spinner)} />
    </Clip>
    <Card>kept</Card>
  </div>
);
`;

  expect(removeElement(source, at(source, "<Clip"))).toMatchObject({
    source: `import * as stylex from "@stylexjs/stylex";

import { Card } from "../ui.tsx";

const styles = stylex.create({
  root: { padding: 8 },
});

export default () => (
  <div {...stylex.attrs(styles.root)}>
    <Card>kept</Card>
  </div>
);
`,
    start: null,
  });

  const last = `import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  only: { color: "red" },
});

export default () => (
  <main>
    <p {...stylex.attrs(styles.only)}>x</p>
  </main>
);
`;

  expect(removeElement(last, at(last, "<p ")).source).toBe(`export default () => (
  <main>
  </main>
);
`);
});

test("shared styles, keys read in code and exported sheets stay", () => {
  const source = fileOf("pages/dashboard.tsx");
  const edit = removeElement(source, at(source, "<Card>"));

  expect(edit.source).toContain("kpi:");
  expect(edit.source).toContain("Card,");
  expectSound(sample, "pages/dashboard.tsx", source, edit.source);

  const ui = fileOf("ui.tsx");
  const trimmed = removeElement(ui, at(ui, "<span {...stylex.attrs(styles.navBrand)}>"));

  expect(trimmed.source).not.toContain("navBrand");
  expect(trimmed.source).toContain("export const { row } = styles;");
  expectSound(sample, "ui.tsx", ui, trimmed.source);
});

test("the outermost element cannot be removed or duplicated", () => {
  const source = fileOf("posters/quote.tsx");

  expect(lockOf(() => removeElement(source, at(source, "<div")))).toContain("outermost");
  expect(lockOf(() => duplicateElement(source, at(source, "<div")))).toContain("outermost");

  const fragment = `export default () => (\n  <>\n    <div />\n  </>\n);\n`;

  expect(lockOf(() => removeElement(fragment, at(fragment, "<div")))).toContain("outermost");
});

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

test("random sequences of 200 structure edits always compile and undo by diff", () => {
  for (const seed of [1, 2]) {
    const pick = random(seed);

    const files = new Map([
      ...sample,
      ["new/page.tsx", newArtboardSource("page", "New page")],
      ["new/image.tsx", newArtboardSource("image", "New image")],
      ["new/video.tsx", newArtboardSource("video", "New video")],
    ]);

    const start = new Map(files);
    const history: { file: string; before: string; after: string }[] = [];

    while (history.length < 200) {
      // The new artboards are three files of thirty: give them their share.
      const file = pick(
        pick([[...files.keys()], [...files.keys()].filter((name) => name.startsWith("new/"))]),
      );

      const before = files.get(file) ?? "";

      const starts = [
        ...new Set([
          ...readElements(before).map((element) => element.start),
          ...flatten(readLayers(before)).map((layer) => layer.start),
        ]),
      ];

      const operation = pick(["insert", "insert", "move", "duplicate", "remove"]);
      let edit: StructureEdit;

      try {
        if (operation === "insert") {
          edit = insertElement(before, pick(KINDS), pick(starts), pick(PLACES));
        } else if (operation === "move") {
          edit = moveElement(before, pick(starts), pick(starts), pick(PLACES));
        } else if (operation === "duplicate") {
          edit = duplicateElement(before, pick(starts));
        } else {
          edit = removeElement(before, pick(starts));
        }
      } catch (error) {
        if (error instanceof AreiaError && error.code === "EDIT_LOCKED") {
          continue;
        }

        throw error;
      }

      expectSound(start, file, before, edit.source);

      if (edit.start !== null) {
        expect(edit.source[edit.start], `${operation} start in ${edit.source}`).toBe("<");
      }

      files.set(file, edit.source);
      history.push({ after: edit.source, before, file });
    }

    for (const { after, before, file } of history.toReversed()) {
      const current = files.get(file) ?? "";
      const diff = diffToEdit(file, before, after);

      if (diff !== null) {
        const restored = current.slice(diff.start, diff.start + diff.insert.length);
        expect(restored).toBe(diff.insert);
        files.set(
          file,
          current.slice(0, diff.start) +
            before.slice(diff.start, diff.end) +
            current.slice(diff.start + diff.insert.length),
        );
      }
    }

    expect(files).toEqual(start);
  }
});

const parseHex = (value: string): readonly [number, number, number] => [
  Number.parseInt(value.slice(1, 3), 16),
  Number.parseInt(value.slice(3, 5), 16),
  Number.parseInt(value.slice(5, 7), 16),
];

const luminance = (hex: string): number => {
  const [r, g, b] = parseHex(hex).map((channel) => {
    const unit = channel / 255;

    return unit <= 0.03928 ? unit / 12.92 : ((unit + 0.055) / 1.055) ** 2.4;
  });

  return 0.2126 * (r ?? 0) + 0.7152 * (g ?? 0) + 0.0722 * (b ?? 0);
};

const contrast = (first: string, second: string): number => {
  const [light, dark] = [luminance(first), luminance(second)].toSorted((a, b) => b - a);

  return ((light ?? 0) + 0.05) / ((dark ?? 0) + 0.05);
};

const colorDistance = (first: string, second: string): number => {
  const [r1, g1, b1] = parseHex(first);
  const [r2, g2, b2] = parseHex(second);

  return Math.hypot(r1 - r2, g1 - g2, b1 - b2);
};

test("new element default colors stay visible on page, image and video artboards", () => {
  const kinds: readonly ElementKind[] = [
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

  for (const board of ["page", "image", "video"] as const) {
    const base = newArtboardSource(board, "Demo");
    const rootStyle = new Map(readStyle(base, "styles.root").map((s) => [s.property, s.value]));
    const bg = rootStyle.get("backgroundColor") ?? "#ffffff";
    const fg = rootStyle.get("color") ?? "#0f172a";

    for (const kind of kinds) {
      const edit = insertElement(base, kind, at(base, "<div"), "inside");

      if (edit.start === null) {
        throw new Error(`insert ${kind} failed`);
      }

      const element = readElements(edit.source).find((entry) => entry.start === edit.start);
      const styleId = element?.styles.at(-1);

      if (styleId === undefined) {
        throw new Error(`no style for ${kind}`);
      }

      const props = new Map(readStyle(edit.source, styleId).map((s) => [s.property, s.value]));
      const fill = props.get("backgroundColor");
      const border = props.get("borderColor");
      const text = props.get("color");

      if (fill?.startsWith("#")) {
        const visible =
          contrast(fill, bg) >= 1.45 ||
          colorDistance(fill, bg) >= 120 ||
          (border?.startsWith("#") === true && contrast(border, bg) >= 1.45);

        expect(visible, `${kind} fill ${fill} on ${board} (${bg})`).toBe(true);
      }

      if (text !== undefined) {
        const effectiveText = text === "inherit" ? fg : text;
        const surface = fill?.startsWith("#") ? fill : bg;

        expect(
          contrast(effectiveText, surface),
          `${kind} text ${effectiveText} on ${board} surface ${surface}`,
        ).toBeGreaterThanOrEqual(4.5);
      }
    }
  }
});

test("removing a list drops its data when nothing else reads it", () => {
  const source = `const crew = ["ann", "bo"];
const extra = [1, 2];

export default () => (
  <main>
    <ul>
      {crew.map((name) => (
        <li key={name}>{name}</li>
      ))}
    </ul>
    <ol>
      {crew.map((name) => (
        <li key={name}>{name}</li>
      ))}
    </ol>
  </main>
);
`;

  const one = removeElement(source, at(source, "<ul>"));

  expect(one.source).toContain("const crew");
  expect(one.source).toContain("const extra");
  expect(one.source).not.toContain("<ul>");

  const both = removeElement(one.source, at(one.source, "<ol>"));

  expect(both.source).not.toContain("const crew");
  expect(both.source).not.toContain("<ol>");
  expect(both.source).toContain("const extra");
  expectSound(sample, "lists.tsx", source, both.source);
});

test("removing a list keeps data whose making runs code", () => {
  for (const data of ['[track("crew")]', '[{ name: fetch("/crew") }]', "[...load()]"]) {
    const source = `const crew = ${data};

export default () => (
  <main>
    <ul>
      {crew.map((name) => (
        <li key={name}>{name}</li>
      ))}
    </ul>
  </main>
);
`;

    expect(removeElement(source, at(source, "<ul>")).source).toContain(`const crew = ${data};`);
  }
});

test("removing a list keeps data that is exported, local or still read", () => {
  const source = `export const shared = ["ann", "bo"];

export default () => {
  const label = "hi";

  return (
    <main>
      <ul>
        {shared.map((name) => (
          <li key={name}>{name}</li>
        ))}
      </ul>
      <p>{label}</p>
    </main>
  );
};
`;

  const list = removeElement(source, at(source, "<ul>"));

  expect(list.source).not.toContain("<ul>");
  expect(list.source).toContain("export const shared");

  const words = removeElement(source, at(source, "<p>"));

  expect(words.source).not.toContain("<p>");
  expect(words.source).toContain('const label = "hi"');
});
