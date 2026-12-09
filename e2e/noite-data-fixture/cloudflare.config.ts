// Worker config for the `cf` CLI, converted by Noite to the wrangler.json
// Cello deploys. Derived from Noite's own e2e sample (Apache-2.0,
// ryuzcorp/noite e2e/test); trimmed to the bindings the data probes need.
import { bindings, defineConfig, defineWorker, exports } from "cf/config";

import * as entrypoint from "./index.ts" with { type: "cf-worker" };

const worker = defineWorker({
  compatibilityDate: "2026-01-01",
  entrypoint,
  env: {
    COUNTER: bindings.durableObject({
      exportName: "Counter",
      worker: "outer-data-fixture",
    }),
    DB: bindings.d1({ name: "demo" }),
    FILES: bindings.r2({ name: "uploads" }),
  },
  exports: {
    Counter: exports.durableObject({ storage: "sqlite" }),
  },
  name: "outer-data-fixture",
});

export default defineConfig({ worker });
