import { voidIlha } from "@ilha/void/plugin";
import stylex from "@stylexjs/unplugin/vite";
import { defineConfig } from "vite-plus";
import { voidPlugin } from "void";

// App-owned config: vitest `test` block and the build task only. Lint,
// fmt and staged live in the root vite.config.ts. Void + Ilha render the
// console pages; StyleX compiles `stylex.create()` in app code with
// `useCSSLayers` so the app atoms join coatx's `priority1..7` layers (the
// app wins ties by loading after coatx — see `layout.tsx` import order).
// In dev the atoms are served from `/virtual:stylex.css` via the plugin's
// own `virtual:stylex:runtime` module (`devMode: "full"`, imported
// dev-only in `layout.tsx`). Production inlines the atoms into the
// client's CSS asset.
const IS_TEST = Boolean(process.env.VITEST);

export default defineConfig({
  build: {
    // Hashed console assets live under `_console/`, never the website's
    // `_astro/`: the Rust server caches that folder as immutable, and the
    // assemble step copies only `console*.html` + `_console/`.
    assetsDir: "_console",
  },
  test: {
    environment: "node",
    include: ["pages/**/*.test.{ts,tsx}"],
    setupFiles: ["./test-setup.ts"],
  },
  run: {
    tasks: {
      // No cache: Void's own caches defeat file tracking, and a stale
      // console must never ship. The strip step runs after every build
      // (see scripts/strip-hole-styles.mjs): prerendered hole styles
      // must never reach the served HTML.
      build: {
        command: "bun ./node_modules/vite-plus/bin/vp build && bun ./scripts/strip-hole-styles.mjs",
        cache: false,
      },
    },
  },
  plugins: IS_TEST
    ? []
    : [
        voidPlugin(),
        voidIlha(),
        stylex({ useCSSLayers: true, devMode: "full", devPersistToDisk: true }),
      ],
});
