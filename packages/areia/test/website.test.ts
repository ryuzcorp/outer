import { expect, test } from "vite-plus/test";

import type { FileContent, ProjectFiles } from "../src/project.ts";
import { createWebsite } from "../src/website/index.ts";

const HEADLINE = `It's "live" <now> & free`;

const entrySource = (name: string): string => `import { composition } from "areia";

import { Card } from "./parts/card.tsx";

export default composition({
  duration: 2000,
  frameRate: 30,
  height: 720,
  name: ${JSON.stringify(name)},
  view: () => <Card headline={${JSON.stringify(HEADLINE)}} />,
  width: 1280,
});
`;

const cardSource = `import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";

import { Clip } from "areia";

const rise = stylex.keyframes({
  from: { opacity: 0 },
  to: { opacity: 1 },
});

const styles = stylex.create({
  headline: {
    animationDuration: "700ms",
    animationName: rise,
  },
});

export const Card = ({ headline }: { headline: string }) => {
  const count = atom(0);

  return (
    <Clip>
      <main>
        <h1 {...stylex.attrs(styles.headline)}>{headline}</h1>
        <img alt="logo" src="./logo.png" />
        <button type="button" onclick={() => count.update((n: number) => n + 1)}>
          {count}
        </button>
      </main>
    </Clip>
  );
};
`;

// A 1x1 transparent PNG: signature, IHDR, one-deflated-pixel IDAT, IEND.
const LOGO_PNG = new Uint8Array([
  137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0,
  0, 31, 21, 196, 137, 0, 0, 0, 11, 73, 68, 65, 84, 120, 156, 99, 96, 0, 2, 0, 0, 5, 0, 1, 122, 94,
  171, 63, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
]);

const fixture = (name: string): ProjectFiles => {
  const entries: [string, FileContent][] = [
    ["site.composition.tsx", entrySource(name)],
    ["parts/card.tsx", cardSource],
    ["parts/logo.png", LOGO_PNG],
    ["notes.txt", 'side-effect free: from "areia" stays as is'],
  ];

  return new Map(entries);
};

const textOf = (writes: ReadonlyMap<string, FileContent>, path: string): string => {
  const content = writes.get(path);

  if (content instanceof Uint8Array || content === undefined) {
    throw new Error(`missing text file ${path}`);
  }

  return content;
};

test("moves user files under pages/_site and rewrites only the areia specifier", () => {
  const { writes, deletes } = createWebsite(fixture("Harbor Light"));

  expect(textOf(writes, "pages/_site/site.composition.tsx")).toContain('from "./areia/index.ts"');
  expect(textOf(writes, "pages/_site/parts/card.tsx")).toContain('from "../areia/index.ts"');
  expect(textOf(writes, "pages/_site/parts/card.tsx")).toContain('src="./logo.png"');
  // Binary and non-text files pass through byte-identical.
  expect(writes.get("pages/_site/parts/logo.png")).toEqual(LOGO_PNG);
  expect(writes.get("pages/_site/notes.txt")).toBe('side-effect free: from "areia" stays as is');
  // The vendored runtime ships with the site.
  expect(textOf(writes, "pages/_site/areia/index.ts")).toContain("composition");
  expect(deletes).toEqual([
    "pages/_index.test.tsx",
    "pages/_layout.test.tsx",
    "pages/_nav.ts",
    "pages/_pwa.ts",
    "pages/settings.server.ts",
    "pages/settings.tsx",
  ]);
});

test("generated files embed no user text", () => {
  const { writes } = createWebsite(fixture("Harbor Light"));

  for (const path of ["pages/index.tsx", "pages/index.server.ts", "pages/layout.tsx"]) {
    expect(textOf(writes, path)).not.toContain(HEADLINE);
  }

  expect(textOf(writes, "pages/index.tsx")).toContain('from "./_site/site.composition.tsx"');
  expect(textOf(writes, "pages/style.css")).toContain("margin:0");
  expect(textOf(writes, "pages/layout.tsx")).toContain('"./style.css"');
  expect(textOf(writes, "pages/layout.tsx")).toContain("virtual:stylex:runtime");
  expect(textOf(writes, "pages/layout.tsx")).not.toContain("coatx");
});

test("hostile paths never reach the zip", () => {
  for (const hostile of ["../evil.ts", "back\\slash.ts", "__proto__/polluted.ts", "CON.txt"]) {
    const files: ProjectFiles = new Map([
      ["site.composition.tsx", entrySource("Hostile")],
      [hostile, "export default 1"],
    ]);

    expect(() => createWebsite(files)).toThrow();
  }

  const clash: ProjectFiles = new Map([
    ["site.composition.tsx", entrySource("Clash")],
    ["parts/card.tsx", "export default 1"],
    ["PARTS/CARD.tsx", "export default 2"],
  ]);

  expect(() => createWebsite(clash)).toThrow();
});

test("nested entries resolve from their own directory", () => {
  const files: ProjectFiles = new Map([
    ["deep/spot.composition.tsx", entrySource("Deep")],
    ["deep/parts/card.tsx", cardSource],
  ]);

  const { writes } = createWebsite(files);

  expect(writes.get("pages/index.tsx")).toContain('from "./_site/deep/spot.composition.tsx"');
  expect(writes.get("pages/_site/deep/parts/card.tsx")).toContain('from "../../areia/index.ts"');
});
