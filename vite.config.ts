import { defineConfig } from "vite-plus";

// Workspace root config: owns lint, fmt, staged and the task graph.
// App configs keep only what is theirs (vitest `test` blocks, framework
// settings). `vp lint` / `vp fmt` / `vp check` from the root apply these
// settings across packages; from a package dir they still use the root
// settings unless that package defines its own block (don't).
//
// Globs resolve from this file: use workspace paths (apps/website/**).
// Vite+ covers the apps, the shared packages and the root scripts. The Rust
// crates hold byte-exact test fixtures, so they and the rest stay out.
const ignorePatterns = [
  "**/dist/**",
  "**/.astro/**",
  "**/.blume/**",
  "**/.blume-verify/**",
  "**/node_modules/**",
  "apps/website/docs/**",
  "apps/website/public/**",
  "apps/website/brand-src/**",
  "apps/dashboard/public/**",
  "dist/**",
  "crates/**",
  "e2e/**",
  "deploy/**",
  "docker/**",
  ".github/**",
  "*.md",
];
export default defineConfig({
  fmt: {
    ignorePatterns,
  },
  lint: {
    ignorePatterns,
  },
  staged: {
    "*": "vp check --fix",
  },
  run: {
    tasks: {
      // The one output dir the Rust server serves (OUTER_SITE_DIR):
      // both apps build in parallel, then their outputs merge into
      // dist/site. No cache: the app builds are uncached, and a stale
      // dist/site must never ship to a release.
      build: {
        command: "bun ./scripts/assemble-site.mjs",
        dependsOn: ["outer-website#build", "outer-dashboard#build"],
        cache: false,
      },
      // Hand-written landing links must resolve in the assembled site
      // (Blume validate only knows Blume's own routes). Runs after build.
      // Uncached: a skipped link check is a missed broken link.
      "check:links": {
        command: "bun ./apps/website/scripts/check-landing-links.mjs ./dist/site",
        dependsOn: ["build"],
        cache: false,
      },
    },
  },
});
