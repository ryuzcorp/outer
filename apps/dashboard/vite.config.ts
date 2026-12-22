import { defineConfig } from "vite-plus";

// App-owned config: vitest `test` block and the build task only. Lint,
// fmt and staged live in the root vite.config.ts. The Astro build task is
// cached; the lockfile and workspace manifests are explicit inputs (a
// dependency change must miss even though the build never reads them).
export default defineConfig({
  test: {
    environment: "node",
    include: ["src/**/*.test.{ts,tsx}"],
  },
  run: {
    tasks: {
      // No cache: same reason as the website build — Astro's own caches
      // defeat file tracking, and a stale console must never ship.
      build: {
        command: "bun ./node_modules/.bin/astro build",
        cache: false,
      },
    },
  },
});
