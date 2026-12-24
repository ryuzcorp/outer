import { expect, test } from "vite-plus/test";

import { compileEntries } from "../src/compiler/index.ts";
import { copyElement, pasteElement, readLayers, readRendered } from "../src/source/index.ts";

const ui = `import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({ button: { color: "red" } });

export const Button = ({ children }: { children: string }) => (
  <a {...stylex.attrs(styles.button)}>{children}</a>
);

export const Nav = () => (
  <nav>
    <Button>Sign in</Button>
  </nav>
);
`;

const page = `import * as stylex from "@stylexjs/stylex";

import { Button, Nav } from "../ui.tsx";

const spin = stylex.keyframes({ to: { rotate: "1turn" } });

const styles = stylex.create({
  title: { animationName: spin, color: "blue" },
});

export default function Home({ name }: { name: string }) {
  return (
    <div>
      <Nav />
      <h1 {...stylex.attrs(styles.title)}>Hello</h1>
      <Button>Start</Button>
      <p>{name}</p>
    </div>
  );
}
`;

const empty = `export default function Other() {
  return (
    <div></div>
  );
}
`;

const files = new Map([
  ["ui.tsx", ui],
  ["pages/home.tsx", page],
  ["other.tsx", empty],
]);

const startOf = (source: string, tag: string): number => source.indexOf(`<${tag}`);

test("a pasted element brings its styles, keyframes and imports to another folder", () => {
  const clipping = copyElement(page, "pages/home.tsx", startOf(page, "h1"));
  const button = copyElement(page, "pages/home.tsx", startOf(page, "Button>Start"));
  const root = readLayers(empty)[0]?.start ?? 0;
  const first = pasteElement(empty, "other.tsx", clipping, root, "inside");

  const both = pasteElement(
    first.source,
    "other.tsx",
    button,
    readLayers(first.source)[0]?.start ?? 0,
    "inside",
  );

  const next = new Map(files).set("other.tsx", both.source);

  compileEntries(next, ["other.tsx"]);
  expect(readLayers(both.source)[0]?.children.map((layer) => layer.tag)).toEqual(["h1", "Button"]);
  expect(both.source).toContain('from "./ui.tsx"');
  expect(both.source.slice(both.start ?? 0, (both.start ?? 0) + 7)).toBe("<Button");
});

test("markup that reads its component's own values stays where it is", () => {
  expect(() => copyElement(page, "pages/home.tsx", startOf(page, "p>"))).toThrow(
    "uses values from its component",
  );
});

test("each canvas node names the element of the artboard that draws it", () => {
  const drawn = readRendered(files, "pages/home.tsx");

  const owners = drawn
    .filter((node) => node.file === "ui.tsx" && node.start === startOf(ui, "a "))
    .map((node) => [node.copy, node.owner, node.root]);

  // The nav's own button comes first on the canvas, the page's second.
  expect(owners).toEqual([
    [0, startOf(page, "Nav />"), false],
    [1, startOf(page, "Button>Start"), true],
  ]);
});
