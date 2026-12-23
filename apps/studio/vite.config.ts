import { readFile, rm, writeFile } from "node:fs/promises";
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
        durable_objects,
        main,
        migrations,
        name,
      } = JSON.parse(await readFile(path.join(dist, "ssr/wrangler.json"), "utf-8"));

      const config = {
        assets: { ...assets, directory: "client", run_worker_first: true },
        compatibility_date,
        compatibility_flags,
        durable_objects,
        main: `ssr/${main}`,
        migrations,
        name,
        vars: {},
      };

      await writeFile(path.join(dist, "wrangler.json"), `${JSON.stringify(config, null, 2)}\n`);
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
});
