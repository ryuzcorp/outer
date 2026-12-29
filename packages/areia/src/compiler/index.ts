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
  /** Resolved file dependencies by path, in discovery order. */
  readonly graph: ReadonlyMap<string, readonly string[]>;
  readonly css: string;
  readonly entry: string;
  /** Per-file compile errors when `isolate` keeps other artboards alive. */
  readonly errors?: ReadonlyMap<string, string>;
}

/** Whether a project file is an asset: anything the compiler does not build. */
export const isAssetPath = (path: string): boolean =>
  !/\.tsx?$/u.test(path) && !path.endsWith(".css");

/** Every file one entry reaches, following the compiled import graph. */
export const closureOf = (
  graph: ReadonlyMap<string, readonly string[]>,
  entry: string,
): string[] => {
  const seen = new Set<string>([entry]);
  const queue = [entry];
  const files: string[] = [];

  while (queue.length > 0) {
    const path = queue.pop() ?? "";
    files.push(path);

    for (const dep of graph.get(path) ?? []) {
      if (!seen.has(dep)) {
        seen.add(dep);
        queue.push(dep);
      }
    }
  }

  return files;
};

/**
 * The asset paths one entry reaches, following the compiled import graph:
 * each frame loads only these, instead of every asset of the project.
 */
export const assetsOfEntry = (compiled: CompiledProject, entry: string): string[] =>
  closureOf(compiled.graph, entry).filter(isAssetPath);

export interface CompileOptions {
  /** Isolate a broken file to its own module instead of aborting the build. */
  readonly isolate?: boolean;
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

/** Advance past a quoted CSS string starting at `start`; -1 when unclosed. */
const scanCssString = (css: string, start: number, quote: string): number => {
  for (let index = start + 1; index < css.length; index += 1) {
    const ch = css[index] ?? "";

    if (ch === "\\") {
      if (index + 1 >= css.length) {
        return -1;
      }

      index += 1;
    } else if (ch === quote) {
      return index;
    } else if (ch === "\n" || ch === "\r" || ch === "\f") {
      return -1;
    }
  }

  return -1;
};

const CLOSERS = new Map([
  ["(", ")"],
  ["[", "]"],
  ["{", "}"],
]);

const CLOSE_SET = new Set([")", "]", "}"]);

const isForbiddenCssMarker = (css: string, index: number): boolean =>
  css.startsWith("*/", index) || css.startsWith("<!--", index) || css.startsWith("-->", index);

/**
 * Whether a CSS chunk is structurally balanced so it cannot leak comments,
 * strings or unclosed blocks into later rules of the shared stylesheet.
 */
const isSafeCssChunk = (css: string): boolean => {
  const stack: string[] = [];

  for (let index = 0; index < css.length; index += 1) {
    const ch = css[index] ?? "";

    if (ch === '"' || ch === "'") {
      const end = scanCssString(css, index, ch);

      if (end === -1) {
        return false;
      }

      index = end;
      continue;
    }

    if (css.startsWith("/*", index)) {
      const close = css.indexOf("*/", index + 2);

      if (close === -1) {
        return false;
      }

      index = close + 1;
      continue;
    }

    if (isForbiddenCssMarker(css, index)) {
      return false;
    }

    if (ch === "\\") {
      if (index + 1 >= css.length) {
        return false;
      }

      index += 1;
      continue;
    }

    const closer = CLOSERS.get(ch);

    if (closer !== undefined) {
      stack.push(closer);
    } else if (CLOSE_SET.has(ch) && stack.pop() !== ch) {
      return false;
    }
  }

  return stack.length === 0;
};

const isSafeRule = (rule: Rule): boolean => {
  const [, style] = rule;

  return (
    isSafeCssChunk(style.ltr) &&
    (style.rtl === undefined || style.rtl === null || isSafeCssChunk(style.rtl))
  );
};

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
  options?: CompileOptions,
): CompiledProject => {
  const [first] = entries;

  if (first === undefined) {
    throw new AreiaError("COMPOSITION_INVALID", "a studio needs an entry");
  }

  const isolate = options?.isolate === true;
  const errors = new Map<string, string>();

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

    for (const rule of metadata?.stylex ?? []) {
      if (isSafeRule(rule)) {
        rules.push(rule);
      }
    }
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
        if (isolate) {
          try {
            compileCached(path, String(source));
          } catch (error) {
            current = null;
            const message = messageOf(error instanceof Error ? error : new Error(String(error)));
            errors.set(path, message);
            modules.set(path, `throw new Error(${JSON.stringify(message)});`);
          }
        } else {
          compileCached(path, String(source));
        }
      } else if (path.endsWith(".css")) {
        const text = String(source);

        if (isSafeCssChunk(text)) {
          styles.push(text);
        }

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

  const css = [...styles, stylex.processStylexRules(rules, { useLayers: true })].join("\n");

  const graph = new Map<string, readonly string[]>(
    [...fresh].map(([path, module]) => [path, module.deps] as const),
  );

  if (errors.size > 0) {
    return { assets, css, entry: first, errors, graph, modules };
  }

  return { assets, css, entry: first, graph, modules };
};
