/**
 * The website change set: turn the untouched VICE `app` template into a site
 * that shows one composition full page. Pure: overlay `writes` on the
 * template files and apply `deletes`, and the result passes the template's
 * own `bun run check` and `bun run build`.
 *
 * User files move to `pages/_site/<path>` (the `_` prefix keeps them out of
 * the route table) and the vendored runtime to `pages/_site/areia/`, because
 * this `areia` is not on npm. Only the bare `"areia"` specifier in user
 * sources is rewritten, to the relative runtime path. `pages/index.tsx`
 * re-exports the composition's view and `pages/index.server.ts` reads its
 * name at runtime, so no generated file embeds user text.
 */
import { checkProjectPath } from "../live/paths.ts";
import { findEntry, isTextFile } from "../project.ts";
import type { FileContent, ProjectFiles } from "../project.ts";
import { runtimeFiles } from "../runtime-files.ts";

export interface WebsiteChangeSet {
  readonly writes: ProjectFiles;
  readonly deletes: readonly string[];
}

/** Template files with no counterpart in a composition site. */
const DELETES = [
  "pages/_index.test.tsx",
  "pages/_layout.test.tsx",
  "pages/_nav.ts",
  "pages/_pwa.ts",
  "pages/settings.server.ts",
  "pages/settings.tsx",
] as const;

/** Matches `from "areia"`, `import "areia"` and `import("areia")`. */
const AREIA_SPECIFIER = /(?<prefix>from\s+|import\s*\(\s*|import\s+)(?<quote>["'])areia\k<quote>/gu;

/** The runtime path as seen from a user file already moved under `pages/_site/`. */
const runtimeTarget = (sitePath: string): string => {
  const depth = sitePath.split("/").length - 1;

  return `${depth === 0 ? "./" : "../".repeat(depth)}areia/index.ts`;
};

export const createWebsite = (files: ProjectFiles): WebsiteChangeSet => {
  const taken = new Set<string>();

  for (const path of files.keys()) {
    const problem = checkProjectPath(path, taken);

    if (problem !== null) {
      throw new Error(`cannot export ${path}: ${problem}`);
    }

    taken.add(path);
  }

  const entry = findEntry(files);
  const writes = new Map<string, FileContent>();

  for (const [path, content] of files) {
    const rewritten =
      content instanceof Uint8Array || !isTextFile(path)
        ? content
        : content.replaceAll(
            AREIA_SPECIFIER,
            (_match, prefix: string, quote: string) =>
              `${prefix}${quote}${runtimeTarget(path)}${quote}`,
          );

    writes.set(`pages/_site/${path}`, rewritten);
  }

  for (const [name, source] of runtimeFiles) {
    writes.set(`pages/_site/areia/${name}`, source);
  }

  // `JSON.stringify` is the escaping: paths stay valid specifiers even quoted.
  writes.set(
    "pages/index.tsx",
    `import entry from ${JSON.stringify(`./_site/${entry}`)};

export default entry.view;
`,
  );
  writes.set(
    "pages/index.server.ts",
    `import { defineHead } from "void";

import entry from ${JSON.stringify(`./_site/${entry}`)};

export const head = defineHead(() => ({ title: entry.name }));
`,
  );
  // `style.css` is the host the StyleX unplugin appends the composition's
  // atoms into: with no imported stylesheet the atoms ship as an unlinked
  // `stylex.css` and the site renders unstyled. It matches the unplugin's
  // `style*.css` preference, and its reset must stay non-empty so the asset
  // is emitted.
  writes.set("pages/style.css", "html,body{margin:0;padding:0}\n");
  writes.set(
    "pages/layout.tsx",
    `import type { View } from "ilha";

import "./style.css";

if (typeof window !== "undefined") {
  // Dev-only StyleX: the unplugin's own runtime pulls /virtual:stylex.css
  // into a style tag and refreshes it over HMR. import.meta.env.DEV
  // compiles to false in production, dropping the branch (and the virtual
  // chunk) from the build.
  if (import.meta.env.DEV) {
    import("virtual:stylex:runtime");
  }
}

// The composition paints the whole viewport, so the shell is only children.
const Layout = ({ children }: { children?: View }) => (
  <>{children}</>
);

export default Layout;
`,
  );

  return { writes, deletes: [...DELETES] };
};
