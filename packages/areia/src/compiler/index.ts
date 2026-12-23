import { availablePlugins, availablePresets, transform } from "@babel/standalone";
import type { Rule } from "@stylexjs/babel-plugin";
import stylex from "@stylexjs/babel-plugin/lib/index.browser.js";

import { findEntry, resolveImport, SOURCE_ATTRIBUTE } from "../project.ts";
import type { ProjectFiles } from "../project.ts";
import { runtimeFiles } from "../runtime-files.ts";
import { AreiaError } from "../runtime/error.ts";

export interface CompiledProject {
  /** CommonJS bodies by path. `require` receives already resolved paths. */
  readonly modules: ReadonlyMap<string, string>;
  /** Paths of imported images, fonts, audio and other non-code files. */
  readonly assets: readonly string[];
  readonly css: string;
  readonly entry: string;
}

/** HTML and SVG elements, and the two `areia` components with a time. */
const MARKED = /^(?:[a-z].*|Audio|Clip)$/u;

/** Packages a project may import; `run.ts` provides them. */
export const PACKAGES = ["@stylexjs/stylex", "ilha", "ilha/jsx-runtime"];

const RUNTIME = "node_modules/areia/";

/**
 * Babel is here only for StyleX, whose browser compiler is a Babel plugin.
 * Meta's oxc-based `@stylexjs/rust-plugin` can replace this file once it is
 * published with a browser build.
 */

/** The parts of Babel's AST these two small plugins touch. */
interface ImportPath {
  readonly node: { source: { value: string } | null };
}

interface JsxPath {
  readonly node: { name: { name?: string }; attributes: object[] };
  readonly parent: { start: number };
}

/** Babel's messages start with "/file.tsx: " and continue with a code frame. */
const messageOf = (error: Error): string =>
  (error.message.split("\n")[0] ?? "").replace(/^\//u, "");

/**
 * Compile a project for the editor's stage. The exported website is built from
 * the same sources by Vite, so this mirrors its settings: Ilha's JSX runtime
 * and StyleX in cascade layers.
 */
export const compileProject = (project: ProjectFiles): CompiledProject =>
  compileEntries(project, [findEntry(project)]);

/**
 * Per-file transforms from the last build, reused while the file set stays
 * put. A Babel transform depends only on its own source (imports rewrite to
 * resolved paths, which follow the file set, not contents), so an edit
 * recompiles its own file and reuses every other module byte-for-byte. A
 * file added or removed changes resolutions and rebuilds everything.
 */
interface CachedModule {
  readonly code: string;
  readonly content: string;
  /** Resolved file dependencies in discovery order: the walk replays them. */
  readonly deps: readonly string[];
  readonly rules: readonly Rule[];
}

let cache: {
  readonly key: string;
  readonly modules: Map<string, CachedModule>;
} | null = null;

/**
 * Compile every file reachable from `entries`. One studio build shares its
 * modules across all artboards; each artboard loads its own file as entry.
 */
export const compileEntries = (
  project: ProjectFiles,
  entries: readonly string[],
): CompiledProject => {
  const [first] = entries;

  if (first === undefined) {
    throw new AreiaError("COMPOSITION_INVALID", "a studio needs an entry");
  }

  const files: ProjectFiles = new Map([
    ...project,
    ...[...runtimeFiles].map(([name, source]) => [RUNTIME + name, source] as const),
  ]);

  const modules = new Map<string, string>();
  const assets: string[] = [];
  const styles: string[] = [];
  const rules: Rule[] = [];
  const queue = new Set(entries);

  /** Dependencies of the file under transform, in discovery order. */
  let current: string[] | null = null;

  const resolve = (from: string, specifier: string): string => {
    if (PACKAGES.includes(specifier)) {
      return specifier;
    }

    const path =
      specifier === "areia"
        ? `${RUNTIME}index.ts`
        : specifier.startsWith(".") && resolveImport(files, from, specifier);

    if (!path) {
      throw new Error(`cannot import "${specifier}" in the editor`);
    }

    queue.add(path);
    current?.push(path);

    return path;
  };

  const compileModule = (path: string, source: string): void => {
    const rewriteImport = ({ node }: ImportPath): void => {
      if (node.source) {
        node.source.value = resolve(path, node.source.value);
      }
    };

    const markElement = ({ node, parent }: JsxPath): void => {
      if (!path.startsWith(RUNTIME) && MARKED.test(node.name.name ?? "")) {
        node.attributes.push({
          name: { name: SOURCE_ATTRIBUTE, type: "JSXIdentifier" },
          type: "JSXAttribute",
          value: { type: "StringLiteral", value: `${path}:${parent.start}` },
        });
      }
    };

    const areia = () => ({
      visitor: {
        ExportAllDeclaration: rewriteImport,
        ExportNamedDeclaration: rewriteImport,
        ImportDeclaration: rewriteImport,
        JSXOpeningElement: markElement,
      },
    });

    const result = transform(source, {
      filename: path,
      plugins: [
        [stylex, { dev: false, runtimeInjection: false }],
        areia,
        [availablePlugins["transform-react-jsx"], { importSource: "ilha", runtime: "automatic" }],
        availablePlugins["transform-modules-commonjs"],
      ],
      presets: [[availablePresets.typescript, { onlyRemoveTypeImports: true }]],
      sourceType: "module",
    });

    modules.set(path, result?.code ?? "");
    // SAFETY: the StyleX plugin stores the rules it extracted under this key.
    const metadata = result?.metadata as { stylex?: Rule[] } | undefined;
    rules.push(...(metadata?.stylex ?? []));
  };

  // The file set (plus the entry order) decides resolutions, so it keys the
  // cache: the same set reuses every untouched file, a changed set rebuilds.
  const key = `${[...files.keys()].toSorted().join("\n")}\n${entries.join("\n")}`;
  const stored = cache?.key === key ? cache.modules : null;
  const fresh = new Map<string, CachedModule>();

  const compileCached = (path: string, source: string): void => {
    const hit = stored?.get(path);

    // Same content under the same file set resolves the same way, so the
    // walk replays the stored edges instead of transforming to find them.
    if (hit && hit.content === source) {
      modules.set(path, hit.code);
      rules.push(...hit.rules);

      for (const dep of hit.deps) {
        queue.add(dep);
      }

      fresh.set(path, hit);

      return;
    }

    const before = rules.length;
    const deps: string[] = [];
    current = deps;
    compileModule(path, source);
    current = null;
    fresh.set(path, {
      code: modules.get(path) ?? "",
      content: source,
      deps,
      rules: rules.slice(before),
    });
  };

  try {
    // A Set yields entries added while it is iterated, so this walks the graph.
    for (const path of queue) {
      const source = files.get(path) ?? "";

      if (/\.tsx?$/u.test(path)) {
        compileCached(path, String(source));
      } else if (path.endsWith(".css")) {
        styles.push(String(source));
        modules.set(path, "");
      } else {
        assets.push(path);
      }
    }

    // A changed file may have been visited before its new dependencies were
    // known; the queue above already replays stored edges and transforms
    // the rest, so reaching here means the reachable set settled.
    cache = { key, modules: fresh };
  } catch (error) {
    // SAFETY: Babel, StyleX and `resolve` only throw Error.
    throw new AreiaError("COMPILE_FAILED", messageOf(error as Error), {
      cause: error,
    });
  }

  return {
    assets,
    css: [...styles, stylex.processStylexRules(rules, { useLayers: true })].join("\n"),
    entry: first,
    modules,
  };
};
