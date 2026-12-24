/**
 * The website change set: turn the untouched VICE `app` template into a site
 * with one page per artboard that has an address. Pure: overlay `writes` on
 * the template files and apply `deletes`, and the result passes the
 * template's own `check` and `build`.
 *
 * The files the pages use move to `pages/_site/<path>` (the `_` prefix keeps
 * them out of the route table) and the vendored runtime to
 * `pages/_site/areia/`, because this `areia` is not on npm. Only the bare
 * `"areia"` specifier in user sources is rewritten, to the relative runtime
 * path. Names reach the site only through `pages/_site/areia/pages.json`.
 */
import { checkProjectPath } from "../live/paths.ts";
import { isTextFile } from "../project.ts";
import type { FileContent, ProjectFiles } from "../project.ts";
import { AreiaError } from "../runtime/error.ts";
import { runtimeFiles } from "../runtime-files.ts";
import { websitePages } from "./pages.ts";
import type { PageArtboard, WebsitePage } from "./pages.ts";
import { usedFiles } from "./used.ts";

export { websitePages, type PageArtboard, type WebsitePage, type WebsitePages } from "./pages.ts";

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

/** Where the page list lives: the only generated file that holds user text. */
const LIST = "pages/_site/areia/pages.json";

/** What the site adds beside the project's files, where a project file of
 * the same name in any capitals would be lost. */
const ADDED = new Set(
  [...runtimeFiles.keys(), "pages.json"].map((name) => `areia/${name}`.toLowerCase()),
);

/** The route files of the page at `index`: `/a/b` lives in `pages/a/b/`. */
const routeFiles = ({ file, path }: WebsitePage, index: number): [string, string][] => {
  const folder = path === "/" ? "pages" : `pages${path}`;
  const site = path === "/" ? "./_site" : `${"../".repeat(path.split("/").length - 1)}_site`;

  // Addresses are plain URL segments; a file path is escaped as a string.
  return [
    [
      `${folder}/index.tsx`,
      `import { viewOf } from "${site}/areia/index.ts";
import entry from ${JSON.stringify(`${site}/${file}`)};

export default viewOf(entry);
`,
    ],
    [
      `${folder}/index.server.ts`,
      `import { defineHead } from "void";

import pages from "${site}/areia/pages.json";

export const head = defineHead(() => ({
  title: pages[${String(index)}]?.name,
  titleTemplate: "%s",
}));
`,
    ],
  ];
};

// Each page is as wide as the window and at least as tall, the way an
// artboard fills its frame. Content wider than a small window stays
// reachable by scrolling. The sheet is also where the StyleX unplugin
// appends the atoms: without an imported one they ship unlinked, and the
// site renders unstyled.
const STYLE = `html,
body {
  margin: 0;
  padding: 0;
}

.site {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  grid-template-rows: minmax(100dvh, auto);
  position: relative;
}
`;

const LAYOUT = `import { useRouter } from "@ilha/void";
import type { View } from "ilha";

import pages from "./_site/areia/pages.json";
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

/** The addresses of this site's pages. */
const PAGES = new Set(pages.map(({ path }) => path));

/** A link to another page of the site, clicked the ordinary way. */
const pageLink = (event: MouseEvent): HTMLAnchorElement | null => {
  const link = event.target instanceof Element ? event.target.closest("a[href]") : null;

  return link instanceof HTMLAnchorElement &&
    !event.defaultPrevented &&
    event.button === 0 &&
    !(event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) &&
    (link.target === "" || link.target === "_self") &&
    !link.hasAttribute("download") &&
    link.origin === window.location.origin &&
    link.pathname !== window.location.pathname &&
    PAGES.has(link.pathname)
    ? link
    : null;
};

// Links between pages change the page without loading it again.
const Layout = ({ children }: { children?: View }) => {
  const router = useRouter();

  return (
    <div
      class="site"
      onclick={(event: MouseEvent) => {
        const link = pageLink(event);

        if (link !== null) {
          event.preventDefault();
          router.visit(link.pathname + link.search + link.hash);
        }
      }}
    >
      {children}
    </div>
  );
};

export default Layout;
`;

export const createWebsite = (
  files: ProjectFiles,
  artboards: readonly PageArtboard[],
): WebsiteChangeSet => {
  const taken = new Set<string>();

  for (const path of files.keys()) {
    const problem = checkProjectPath(path, taken);

    if (problem !== null) {
      const said = problem.includes(path) ? problem : `${path} is ${problem}`;

      throw new AreiaError("VALUE_INVALID", `${said}. Rename it, then export again.`);
    }

    taken.add(path);
  }

  const { pages } = websitePages(artboards);

  const used = usedFiles(
    files,
    pages.map(({ file }) => file),
  );

  const writes = new Map<string, FileContent>();

  for (const path of used) {
    if (ADDED.has(path.toLowerCase())) {
      throw new AreiaError(
        "VALUE_INVALID",
        `${path} has the name of a file the website adds. Rename it, then export again.`,
      );
    }

    // SAFETY: usedFiles only names files the project holds.
    const content = files.get(path) as FileContent;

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

  writes.set(
    LIST,
    `${JSON.stringify(
      pages.map(({ name, path }) => ({ name, path })),
      null,
      2,
    )}\n`,
  );

  for (const [index, page] of pages.entries()) {
    for (const [path, source] of routeFiles(page, index)) {
      writes.set(path, source);
    }
  }

  writes.set("pages/style.css", STYLE);
  writes.set("pages/layout.tsx", LAYOUT);

  return { writes, deletes: [...DELETES] };
};
