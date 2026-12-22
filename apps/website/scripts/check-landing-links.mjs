// Check hand-written landing references: `blume validate` only knows Blume's
// own routes, so a typo in Landing.astro would ship silently. This runs
// after `blume build` (see the docs job in .github/workflows/ci.yml) and
// fails when a root-relative URL in the three landings resolves to neither
// a dist file nor a known server route. Anchors (`<a href>`) and assets
// (`<script src>`, `<link href>`, `<img src>`, `<source src>`) are checked.
//
// Known server routes mirror `crates/outer/src/http/mod.rs`: legal pages
// (`/terms`, `/privacy`, `/pl/terms`, `/pl/privacy`) are explicit axum routes
// served from the host dir, and `/console` and `/keys` are platform paths
// outside the website build (`/console` renders from apps/dashboard; run
// this script against the assembled `dist/site`, not the website build
// alone). Everything else must exist in `dist/` — including
// `/signup-source.js`, which ships from the website `public/`.

import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";

const LANDINGS = ["index.html", "pl/index.html", "es/index.html"];

// Platform paths with no dist file behind them. Keep in sync with
// `crates/outer/src/http/mod.rs`.
const KNOWN_SERVER = new Set([
  "/console",
  "/terms",
  "/privacy",
  "/pl/terms",
  "/pl/privacy",
  "/keys",
]);

const refs = (html) =>
  [
    ...html.matchAll(/<(?:a|link)[^>]*?\shref="(\/[^"#]*)(?:#[^"]*)?"/g),
    ...html.matchAll(/<(?:script|img|source)[^>]*?\ssrc="(\/[^"#]*)(?:#[^"]*)?"/g),
    ...html.matchAll(/<option[^>]*?\svalue="(\/[^"#]*)"/g),
  ].map((m) => m[1]);

function resolves(distDir, href) {
  const path = href.split("?")[0].replace(/\/+$/, "") || "/";
  if (KNOWN_SERVER.has(path) || KNOWN_SERVER.has(href.split("?")[0])) {
    return true;
  }
  if (existsSync(join(distDir, path === "/" ? "index.html" : path.slice(1)))) {
    return true;
  }
  const rel = path === "/" ? "index.html" : `${path.slice(1)}.html`;
  if (existsSync(join(distDir, rel))) {
    return true;
  }
  return existsSync(join(distDir, path === "/" ? "" : path.slice(1), "index.html"));
}

export function checkLandingLinks(distDir) {
  const broken = [];
  for (const page of LANDINGS) {
    const html = readFileSync(join(distDir, page), "utf-8");
    for (const href of new Set(refs(html))) {
      if (!resolves(distDir, href)) {
        broken.push(`${page}: ${href}`);
      }
    }
  }
  return broken;
}

if (import.meta.main) {
  const distDir = process.argv[2] ?? join(import.meta.dir, "..", "dist");
  const broken = checkLandingLinks(distDir);
  if (broken.length > 0) {
    console.error(`check-landing-links: ${broken.length} broken href(s):`);
    for (const b of broken) {
      console.error(`  ${b}`);
    }
    process.exit(1);
  }
  console.log("check-landing-links: all landing hrefs resolve");
}
