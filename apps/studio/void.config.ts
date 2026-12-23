import { theme } from "coatx/themes.stylex";
import { defineConfig } from "void/config";

import brand from "./brand.json";

export default defineConfig({
  cloudflare: { name: "areia-editor" },
  head: {
    htmlAttrs: { class: theme("dark"), lang: "en", style: "color-scheme:dark" },
    link: [{ href: "/favicon.svg", rel: "icon", type: "image/svg+xml" }],
    meta: [
      { charset: "utf-8" },
      { content: "width=device-width, initial-scale=1", name: "viewport" },
      { content: brand.description, name: "description" },
    ],
    title: brand.name,
  },
  worker: { compatibility_date: "2026-09-01" },
});
