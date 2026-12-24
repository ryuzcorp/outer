/**
 * What every source edit must leave behind: a file that compiles, names that
 * are all declared and style references that all exist. Plus the sample
 * project the editor opens with, to edit for real.
 */
import { readFileSync, readdirSync } from "node:fs";
import path from "node:path";

import { expect } from "vite-plus/test";

import { compileEntries } from "../src/compiler/index.ts";
import type { ProjectFiles } from "../src/project.ts";
import { walk } from "../src/source/parse.ts";
import { keysOf, referencesIn, sheetsOf } from "../src/source/sheet.ts";
import { readTree } from "../src/source/tree.ts";

const root = path.join(import.meta.dirname, "../../../apps/studio/editor/studio/project");

export const readSample = (): Map<string, string> =>
  new Map(
    readdirSync(root, { recursive: true, withFileTypes: true })
      .filter((entry) => entry.isFile() && entry.name.endsWith(".tsx"))
      .map((entry) => {
        const file = path.join(entry.parentPath, entry.name);

        return [path.relative(root, file).replaceAll(path.sep, "/"), readFileSync(file, "utf-8")];
      }),
  );

/** Names read in `source` that nothing in it declares. */
const unbound = (source: string): string[] => {
  const tree = readTree(source);
  const declared = new Set<string>();

  walk(tree.body, (node) => {
    if (
      node.type === "ImportSpecifier" ||
      node.type === "ImportDefaultSpecifier" ||
      node.type === "ImportNamespaceSpecifier"
    ) {
      declared.add(node.local.name);
    } else if (node.type === "VariableDeclarator" || node.type === "FunctionDeclaration") {
      walk([node.id ?? node], (inner) => {
        if (inner.type === "Identifier") {
          declared.add(inner.name);
        }
      });
    }

    if (node.type === "FunctionDeclaration" || node.type === "ArrowFunctionExpression") {
      walk(node.params, (inner) => {
        if (inner.type === "Identifier") {
          declared.add(inner.name);
        }
      });
    }
  });

  return [...referencesIn(tree, tree.body).names].filter((name) => !declared.has(name)).toSorted();
};

/** `styles.x` references whose `x` is not in the sheet. */
const dangling = (source: string): string[] => {
  const tree = readTree(source);
  const { members } = referencesIn(tree, tree.body);

  const keys = new Map(sheetsOf(tree).map((sheet) => [sheet.name, keysOf(source, sheet.object)]));

  return [...members].filter((member) => {
    const [sheet = "", key = ""] = member.split(".");

    return keys.get(sheet)?.includes(key) === false;
  });
};

/** `after` is `before` edited: it compiles and loses no declaration it needs. */
export const expectSound = (
  project: ProjectFiles,
  file: string,
  before: string,
  after: string,
): void => {
  const files = new Map(project).set(file, after);
  expect(() => compileEntries(files, [file]), after).not.toThrow();
  expect(dangling(after), after).toEqual([]);

  const known = new Set(unbound(before));
  expect(
    unbound(after).filter((name) => !known.has(name)),
    after,
  ).toEqual([]);
};

/** A small seeded generator, so a failing sequence replays. */
export const random = (seed: number): (<T>(items: readonly T[]) => T) => {
  let state = seed;

  return <T>(items: readonly T[]): T => {
    state = (state * 48_271) % 2_147_483_647;

    const item = items[state % items.length];

    if (item === undefined) {
      throw new Error("nothing to pick from");
    }

    return item;
  };
};
