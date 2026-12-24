import { AreiaError } from "./runtime/error.ts";

/**
 * A project is a folder of files: POSIX paths relative to its root, with text
 * for source files and bytes for everything else.
 */
export type FileContent = string | Uint8Array<ArrayBuffer>;

export type ProjectFiles = ReadonlyMap<string, FileContent>;

/**
 * The compiler sets this on every element, as `file:offset` of its JSX, so
 * a click on the canvas leads back to the source.
 */
export const SOURCE_ATTRIBUTE = "data-areia-source";

const TEXT = /\.(?:css|json|md|svg|tsx?)$/u;

export const isTextFile = (path: string): boolean => TEXT.test(path);

/** The file that default-exports the composition. */
export const findEntry = (files: ProjectFiles): string => {
  const entries = [...files.keys()].filter((path) => path.endsWith(".composition.tsx"));

  const [entry] = entries;

  if (entry === undefined || entries.length > 1) {
    throw new AreiaError(
      "COMPOSITION_INVALID",
      `a project needs exactly one *.composition.tsx file, found ${entries.length}`,
    );
  }

  return entry;
};

/** Resolve a relative import the way the exported website's Vite build does. */
export const resolveImport = (
  files: ProjectFiles,
  from: string,
  specifier: string,
): string | null => {
  const { pathname } = new URL(specifier, `file:///${from}`);
  let path: string;

  try {
    path = decodeURIComponent(pathname).slice(1);
  } catch {
    // A `%` that escapes nothing, like `./%`: no file is named that way.
    return null;
  }

  return [path, `${path}.tsx`, `${path}.ts`].find((candidate) => files.has(candidate)) ?? null;
};
