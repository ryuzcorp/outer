/** The files the pages reach, by following what each one imports. */

import { parseSync } from "oxc-parser";

import { resolveImport } from "../project.ts";
import type { ProjectFiles } from "../project.ts";
import { AreiaError } from "../runtime/error.ts";

/** Quoted addresses in a style sheet: `url(...)` and `@import`. */
const CSS_REFERENCE = /(?:url\(\s*|@import\s+)["']?(?<target>[^"')\s;]+)/gu;

/** Every module a source file names, type imports included. */
const specifiersOf = (path: string, source: string): string[] => {
  const { errors, module } = parseSync(path, source);
  const [first] = errors;

  if (first !== undefined) {
    throw new AreiaError("COMPILE_FAILED", `${path} does not compile: ${first.message}`);
  }

  return [
    ...module.staticImports.map((entry) => entry.moduleRequest.value),
    ...module.staticExports.flatMap((statement) =>
      statement.entries.flatMap((entry) => entry.moduleRequest?.value ?? []),
    ),
    // A dynamic import names its module only when it is a plain string.
    ...module.dynamicImports.flatMap(({ moduleRequest }) => {
      const text = source.slice(moduleRequest.start, moduleRequest.end);

      return /^(?<quote>["']).*\k<quote>$/u.test(text) ? [text.slice(1, -1)] : [];
    }),
  ];
};

export const usedFiles = (files: ProjectFiles, entries: readonly string[]): Set<string> => {
  const used = new Set<string>(entries);

  // A Set yields what is added while it is walked, so this follows the graph.
  for (const path of used) {
    const content = files.get(path);

    if (content === undefined) {
      throw new AreiaError("COMPOSITION_INVALID", `${path} is not in the project`);
    }

    if (content instanceof Uint8Array) {
      continue;
    }

    if (/\.tsx?$/u.test(path)) {
      for (const specifier of specifiersOf(path, content)) {
        if (!specifier.startsWith(".")) {
          continue;
        }

        const target = resolveImport(files, path, specifier);

        if (target === null) {
          throw new AreiaError(
            "COMPOSITION_INVALID",
            `${path} imports ${specifier}, which is not in the project`,
          );
        }

        used.add(target);
      }
    } else if (path.endsWith(".css")) {
      for (const match of content.matchAll(CSS_REFERENCE)) {
        // Addresses that are not project files are left for the browser.
        const target = resolveImport(files, path, match.groups?.["target"] ?? "");

        if (target !== null) {
          used.add(target);
        }
      }
    }
  }

  return used;
};
