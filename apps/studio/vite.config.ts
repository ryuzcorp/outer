import { cp, readFile, rm, writeFile } from "node:fs/promises";
import path from "node:path";

import { voidIlha } from "@ilha/void/plugin";
import stylex from "@stylexjs/unplugin/vite";
import basicSsl from "@vitejs/plugin-basic-ssl";
import { defineConfig } from "vite-plus";
import type { Plugin } from "vite-plus";
import { voidPlugin } from "void";

const root = import.meta.dirname;

/**
 * Turn the wrangler config Void emits into the one `cello deploy` reads from
 * the deploy root. It must run after Void's own post-build step.
 */
const celloConfig = (): Plugin => ({
  buildApp: {
    async handler() {
      const dist = path.join(root, "dist");
      // Cello refuses a deploy that contains this Cloudflare-only file.
      await rm(path.join(dist, "client/.assetsignore"), { force: true });

      const {
        assets,
        compatibility_date,
        compatibility_flags,
        d1_databases,
        durable_objects,
        main,
        migrations,
        name,
        r2_buckets,
        vars,
      } = JSON.parse(await readFile(path.join(dist, "ssr/wrangler.json"), "utf-8"));

      const config = {
        assets: { ...assets, directory: "client", run_worker_first: true },
        compatibility_date,
        compatibility_flags,
        // Cello binds D1 by `database_name` (falling back from a missing
        // `database_id`) and reads `*.sql` from each entry's
        // `migrations_dir`; `cello d1 migrations apply` runs them. R2
        // bindings land in the deployment's own bucket under their
        // `bucket_name`.
        ...(d1_databases === undefined ? null : { d1_databases }),
        ...(r2_buckets === undefined ? null : { r2_buckets }),
        durable_objects,
        main: `ssr/${main}`,
        migrations,
        name,
        // Worker vars (OUTER_URL, STUDIO_ORIGIN) reach the worker and
        // the live room through `context.env`; the operator sets them.
        ...(vars === undefined ? null : { vars }),
      };

      await writeFile(path.join(dist, "wrangler.json"), `${JSON.stringify(config, null, 2)}\n`);

      // Cello resolves `migrations_dir` against the deployed wrangler, so
      // the deploy root carries the migrations: `cello d1 migrations
      // apply` runs them from beside this file.
      await cp(path.join(root, "db/migrations"), path.join(dist, "db/migrations"), {
        recursive: true,
      });
    },
    order: "post",
  },
  enforce: "post",
  name: "cello-config",
});

const isTest = process.env.VITEST !== undefined;

export default defineConfig({
  // Its wasm file is found relative to the module, which bundling would move.
  optimizeDeps: {
    exclude: ["oxc-parser", "@oxc-parser/binding-wasm32-wasip1"],
  },
  plugins: isTest
    ? []
    : [
        // Browsers encode video only on secure pages. Localhost counts as
        // secure; opening the editor from another device needs HTTPS.
        process.env.HTTPS === undefined ? null : basicSsl(),
        voidPlugin(),
        voidIlha(),
        stylex({
          devMode: "full",
          devPersistToDisk: true,
          useCSSLayers: true,
        }),
        celloConfig(),
      ],
  // Browsers on a busy CI machine need longer than Vitest's one second.
  test: { expect: { poll: { timeout: 30_000 } } },
});
