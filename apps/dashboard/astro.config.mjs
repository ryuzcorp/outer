import ilha from "@ilha/astro";
import { defineConfig } from "astro/config";
import { outerStylex } from "outer-stylex";

const HERE = import.meta.dirname;

// The console (`/console`, `/console/app`): Ilha islands with StyleX/coatx,
// built as plain Astro. No Blume, no docs. The shells reference the shared
// public assets (`/favicon.svg`, `/og-image.png`, …) by absolute URL —
// those ship from apps/website, and the root assemble step merges both
// builds into one output dir without collisions.
export default defineConfig({
  integrations: [
    ilha({ include: ["**/console/**"] }),
    outerStylex({
      name: "outer-dashboard-stylex",
      roots: [`${HERE}/src/pages/console/_islands`],
      rootDir: HERE,
    }),
  ],
});
