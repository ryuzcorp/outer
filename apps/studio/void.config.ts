import { defineConfig } from "void/config";

import brand from "./brand.json";
import { firstPaintTheme } from "./server/theme-script.ts";

export default defineConfig({
  cloudflare: {
    d1_databases: [
      {
        binding: "DB",
        database_name: "studio",
        migrations_dir: "db/migrations",
      },
    ],
    name: "outer-studio",
  },
  head: {
    htmlAttrs: { lang: "en" },
    link: [{ href: "/favicon.svg", rel: "icon", type: "image/svg+xml" }],
    meta: [
      { charset: "utf-8" },
      { content: "width=device-width, initial-scale=1", name: "viewport" },
      { content: brand.description, name: "description" },
    ],
    script: [{ innerHTML: firstPaintTheme }],
    title: brand.name,
  },
  worker: { compatibility_date: "2026-09-01" },
});
