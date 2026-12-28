import { expect, test } from "vite-plus/test";

import type { FileContent, ProjectFiles } from "../src/project.ts";
import { createWebsite, websitePages } from "../src/website/index.ts";
import type { PageArtboard } from "../src/website/index.ts";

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

const page = (file: string, path: string, name = path, x = 0): PageArtboard => ({
  file,
  name,
  path,
  x,
  y: 0,
});

const fixture = (name: string): ProjectFiles => {
  const entries: [string, FileContent][] = [
    ["site.composition.tsx", entrySource(name)],
    ["parts/card.tsx", cardSource],
    ["parts/logo.png", LOGO_PNG],
    ["pages/about.tsx", 'export default () => <a href="/">Home</a>;\n'],
    ["drafts/unused.tsx", "export default () => <p>not a page</p>;\n"],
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

const site = [
  page("site.composition.tsx", "/", "Home"),
  page("pages/about.tsx", "/about/us", "About"),
];

test("each address gets its page, over only the files the pages use", () => {
  const { writes, deletes } = createWebsite(fixture("Harbor Light"), site);

  expect(textOf(writes, "pages/index.tsx")).toContain('from "./_site/site.composition.tsx"');
  expect(textOf(writes, "pages/about/us/index.tsx")).toContain(
    'from "../../_site/pages/about.tsx"',
  );
  expect(textOf(writes, "pages/about/us/index.server.ts")).toContain(
    'from "../../_site/areia/pages.json"',
  );
  expect(textOf(writes, "pages/_site/site.composition.tsx")).toContain('from "./areia/index.ts"');
  expect(textOf(writes, "pages/_site/parts/card.tsx")).toContain('from "../areia/index.ts"');
  expect(writes.has("pages/_site/drafts/unused.tsx")).toBe(false);
  expect(writes.has("pages/_site/notes.txt")).toBe(false);
  // The vendored runtime ships with the site.
  expect(textOf(writes, "pages/_site/areia/index.ts")).toContain("composition");
  expect(JSON.parse(textOf(writes, "pages/_site/areia/pages.json"))).toEqual([
    { name: "Home", path: "/" },
    { name: "About", path: "/about/us" },
  ]);
  expect(deletes).toContain("pages/settings.tsx");
});

test("imported files travel byte for byte", () => {
  const files = new Map([
    ...fixture("Harbor Light"),
    [
      "pages/about.tsx",
      'import logo from "../parts/logo.png";\nexport default () => <img src={logo} />;\n',
    ],
  ]);

  const { writes } = createWebsite(files, site);

  expect(writes.get("pages/_site/parts/logo.png")).toEqual(LOGO_PNG);
});

test("a name never becomes code", () => {
  const name = '"); process.exit(1); ("';
  const { writes } = createWebsite(fixture("x"), [page("pages/about.tsx", "/", name)]);

  expect(JSON.parse(textOf(writes, "pages/_site/areia/pages.json"))).toEqual([{ name, path: "/" }]);

  for (const path of ["pages/index.tsx", "pages/index.server.ts", "pages/layout.tsx"]) {
    expect(textOf(writes, path)).not.toContain("process.exit");
  }
});

test("artboards without an address stay out, and two may not share one", () => {
  const unaddressed = { file: "drafts/unused.tsx", name: "Draft", x: 0, y: 0 };
  const { pages } = websitePages([unaddressed, ...site]);

  expect(pages.map(({ path }) => path)).toEqual(["/", "/about/us"]);
  expect(() =>
    websitePages([page("a.tsx", "/pricing", "Pricing"), page("b.tsx", "/Pricing", "Plans", 10)]),
  ).toThrow('"Pricing" and "Plans" both have the address /Pricing');
  expect(() => websitePages([unaddressed])).toThrow("No artboard is a page yet");
  expect(() => websitePages([page("a.tsx", "/a b", "Spaced")])).toThrow(
    '"Spaced" has the address /a b',
  );
  expect(() => websitePages([page("a.tsx", "/_hidden")])).toThrow("cannot use");
});

test("without a page at /, the first on the canvas is the front page too", () => {
  const { note, pages } = websitePages([
    page("b.tsx", "/second", "Second", 500),
    page("a.tsx", "/first", "First"),
  ]);

  expect(pages.map(({ file, path }) => [path, file])).toEqual([
    ["/", "a.tsx"],
    ["/first", "a.tsx"],
    ["/second", "b.tsx"],
  ]);
  expect(note).toBe('No page has the address /, so "First" is the front page.');
});

test("hostile paths never reach the zip", () => {
  for (const hostile of ["../evil.ts", "back\\slash.ts", "__proto__/polluted.ts", "CON.txt"]) {
    const files: ProjectFiles = new Map([
      ["site.composition.tsx", entrySource("Hostile")],
      [hostile, "export default 1"],
    ]);

    expect(() => createWebsite(files, [page("site.composition.tsx", "/")])).toThrow();
  }

  const clash: ProjectFiles = new Map([
    ["site.composition.tsx", entrySource("Clash")],
    ["parts/card.tsx", "export default 1"],
    ["PARTS/CARD.tsx", "export default 2"],
  ]);

  expect(() => createWebsite(clash, [page("site.composition.tsx", "/")])).toThrow(
    "PARTS/CARD.tsx differs from parts/card.tsx only in case. Rename it",
  );
});

test("an encoded injection in an import is refused before anything is written", () => {
  const files: ProjectFiles = new Map([
    ["pages/p.tsx", 'import { X } from "./evil.tsx";\nexport default () => <X />;\n'],
    [
      "pages/evil.tsx",
      'import X from "./x%22;globalThis.pwned=1;%22";\nexport default () => <X />;\n',
    ],
  ]);

  expect(() => createWebsite(files, [page("pages/p.tsx", "/")])).toThrow(
    "pages/evil.tsx imports ./x%22;globalThis.pwned=1;%22, which is not in the project",
  );
});

test("a file the site would overwrite is refused by name", () => {
  for (const taken of ["areia/index.ts", "Areia/Pages.json"]) {
    const files: ProjectFiles = new Map([
      ["home.tsx", `import "./${taken}";\nexport default () => <p>home</p>;\n`],
      [taken, "{}"],
    ]);

    expect(() => createWebsite(files, [page("home.tsx", "/")])).toThrow(
      `${taken} has the name of a file the website adds.`,
    );
  }
});

test("nested files resolve from their own directory", () => {
  const files: ProjectFiles = new Map([
    ["deep/spot.composition.tsx", entrySource("Deep")],
    ["deep/parts/card.tsx", cardSource],
  ]);

  const { writes } = createWebsite(files, [page("deep/spot.composition.tsx", "/")]);

  expect(writes.get("pages/index.tsx")).toContain('from "./_site/deep/spot.composition.tsx"');
  expect(writes.get("pages/_site/deep/parts/card.tsx")).toContain('from "../../areia/index.ts"');
});
