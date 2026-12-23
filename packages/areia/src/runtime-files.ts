const sources = import.meta.glob<string>("./runtime/*", {
  eager: true,
  import: "default",
  query: "?raw",
});

/** The source of `areia` as projects see it, by file name. */
export const runtimeFiles: ReadonlyMap<string, string> = new Map(
  Object.entries(sources).map(([path, source]) => [path.slice("./runtime/".length), source]),
);
