import { expect, test } from "vite-plus/test";

import { compileEntries, compileProject } from "../src/compiler/index.ts";
import { resolveImport, SOURCE_ATTRIBUTE } from "../src/project.ts";
import type { FileContent } from "../src/project.ts";
import { readExample } from "./example.ts";

const single = (source: string, extra: [string, FileContent][] = []) =>
  new Map<string, FileContent>([["app.composition.tsx", source], ...extra]);

test("the example compiles with its styles, runtime and element marks", async () => {
  const files = await readExample("launch");
  const { css, entry, modules } = compileProject(files);
  const hero = String(files.get("hero.tsx"));

  expect(entry).toBe("launch.composition.tsx");
  expect([...modules.keys()]).toContain("node_modules/areia/index.ts");
  expect(css).toContain("animation-delay:.2s");
  expect(modules.get("hero.tsx")).toContain(
    `"${SOURCE_ATTRIBUTE}": "hero.tsx:${hero.indexOf("<h1")}"`,
  );
});

test("the source mark counts characters the way String.slice does", () => {
  const source = 'export default { name: "🏝️", view: () => <p>é</p> };';
  const { modules } = compileProject(single(source));

  expect(modules.get("app.composition.tsx")).toContain(
    `app.composition.tsx:${source.indexOf("<p>")}`,
  );
});

test("imports resolve across folders, extensions, CSS and assets", () => {
  const { assets, css, modules } = compileProject(
    single(
      'import "./base.css";\nimport { Box } from "./parts/box";\nexport default { view: Box };',
      [
        ["base.css", "body { margin: 0 }"],
        [
          "parts/box.tsx",
          'import logo from "../logo.png";\nexport const Box = () => <img src={logo} />;',
        ],
        ["logo.png", new Uint8Array([1])],
      ],
    ),
  );

  expect(assets).toEqual(["logo.png"]);
  expect(css).toContain("body { margin: 0 }");
  expect(modules.get("parts/box.tsx")).toContain('require("logo.png")');
});

test("a specifier that does not decode names no file", () => {
  const files = new Map([["motion/a.tsx", ""]]);

  expect(resolveImport(files, "motion/b.tsx", "./%")).toBeNull();
  expect(resolveImport(files, "motion/b.tsx", "./%61")).toBe("motion/a.tsx");
});

test("an encoded injection in an import is refused, never written out", () => {
  const source = 'import X from "./x%22;globalThis.pwned=1;%22";\nexport default () => <X />;';

  expect(() => compileProject(single(source))).toThrow(
    'app.composition.tsx: cannot import "./x%22;globalThis.pwned=1;%22" in the editor',
  );
});

test("failures name the file and the reason", () => {
  expect(() => compileProject(single("export default {"))).toThrow(
    /app\.composition\.tsx: Unexpected token \(1:16\)$/u,
  );
  expect(() => compileProject(single('import "react";'))).toThrow(
    'app.composition.tsx: cannot import "react" in the editor',
  );
  expect(() => compileProject(new Map())).toThrow(
    "a project needs exactly one *.composition.tsx file, found 0",
  );
});

test("poisonous CSS values in one file do not corrupt other artboards in the shared sheet", () => {
  const healthy = `import * as stylex from "@stylexjs/stylex";
const styles = stylex.create({ card: { backgroundColor: "#14b8a6", padding: 24 } });
export default () => <div {...stylex.attrs(styles.card)}>ok</div>;
`;

  for (const value of ["red /*", "a}", "a{", "[a", "a]", "rgb(1))", "a\\", "<!--"]) {
    const broken = `import * as stylex from "@stylexjs/stylex";
const styles = stylex.create({ bad: { color: ${JSON.stringify(value)} } });
export default () => <h1 {...stylex.attrs(styles.bad)}>x</h1>;
`;

    const files = new Map<string, FileContent>([
      ["a.tsx", broken],
      ["b.tsx", healthy],
    ]);

    const compiled = compileEntries(files, ["a.tsx", "b.tsx"]);

    expect(compiled.css, value).toContain("background-color:#14b8a6");
    expect(compiled.css, value).not.toContain("/*");
    expect(compiled.css, value).not.toContain("<!--");
  }
});

test("isolated multi-entry compile keeps healthy artboards working when one file fails", () => {
  const broken = `import * as stylex from "@stylexjs/stylex";
const styles = stylex.create({ bad: { color: "rgb(255 0 0" } });
export default () => <h1 {...stylex.attrs(styles.bad)}>x</h1>;
`;

  const healthy = `import * as stylex from "@stylexjs/stylex";
const styles = stylex.create({ ok: { backgroundColor: "#f59e0b" } });
export default () => <div {...stylex.attrs(styles.ok)}>ok</div>;
`;

  const files = new Map<string, FileContent>([
    ["a.tsx", broken],
    ["b.tsx", healthy],
  ]);

  const compiled = compileEntries(files, ["a.tsx", "b.tsx"], { isolate: true });

  expect(compiled.errors?.get("a.tsx")).toContain("unclosed function");
  expect(compiled.errors?.has("b.tsx")).toBe(false);
  expect(compiled.css).toContain("background-color:#f59e0b");
  expect(compiled.modules.get("b.tsx")).toContain("ok");
  expect(compiled.modules.get("a.tsx")).toContain("throw new Error");
});
