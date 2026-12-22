import { defineConfig } from "vite-plus";

// App-owned config: vitest `test` block and the build task only. Lint,
// fmt and staged live in the root vite.config.ts. The build task caches
// the Blume build plus the sitemap strip as separate sub-tasks; the
// lockfile and workspace manifests are explicit inputs (a dependency
// change must miss even though the build never reads them).
export default defineConfig({
  test: {
    environment: "node",
    include: ["pages/**/*.test.{ts,tsx}", "scripts/**/*.test.{ts,tsx}"],
  },
  run: {
    tasks: {
      // No cache: Blume's incremental build cache (.blume/) makes file
      // tracking nondeterministic — a changed doc page intermittently
      // hits and replays a stale dist. The build takes seconds, and CI
      // and release builds run in fresh environments anyway.
      build: {
        command:
          "bun ./node_modules/blume/bin/blume.mjs build && bun ./scripts/strip-private-sitemap.mjs",
        cache: false,
      },
    },
  },
});
