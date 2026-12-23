const PATH = "../../node_modules/create-vice/templates/app/";

const sources = import.meta.glob<string>("../../node_modules/create-vice/templates/app/**/*", {
  eager: true,
  import: "default",
  query: "?raw",
});

/** The VICE app template, by path. npm drops `.gitignore`, so it is renamed. */
export const template: ReadonlyMap<string, string> = new Map(
  Object.entries(sources).map(([path, source]) => [
    path.slice(PATH.length).replace(/^_gitignore$/u, ".gitignore"),
    source,
  ]),
);
