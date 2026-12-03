// Strip private app routes from Blume's generated sitemap files.
//
// Blume lists every static custom `.astro` page in the sitemap and offers no
// exclusion knob (`seo.sitemap` is on/off plus hreflang alternates), so the
// app-only console pages would be advertised to crawlers. This runs after
// `blume build` (see package.json `build` and docker/Dockerfile) and drops
// the private `<url>` entries in place. Matching is segment-aware, so a docs
// page like `/get-started/console-tour` stays while `/console/app` goes.

import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

// Route prefixes no crawler may index. A sitemap entry is private when its
// path equals a prefix or lives under it (`/console` covers `/console/app`
// and any future console subpage, but not `/console-tour`).
export const PRIVATE_PREFIXES = ["/console"];

const isPrivatePath = (path) =>
  PRIVATE_PREFIXES.some(
    (prefix) => path === prefix || path.startsWith(`${prefix}/`),
  );

const locPath = (loc) => {
  try {
    return new URL(loc.trim()).pathname;
  } catch {
    return null;
  }
};

// Drop private `<url>` entries from one sitemap document. Returns the
// filtered document plus the removed locations for the build log.
export function stripSitemap(xml) {
  const removed = [];
  const filtered = xml.replace(/<url>[\s\S]*?<\/url>/g, (entry) => {
    const loc = entry.match(/<loc>([^<]*)<\/loc>/)?.[1];
    const path = loc ? locPath(loc) : null;
    if (path !== null && isPrivatePath(path)) {
      removed.push(loc.trim());
      return "";
    }
    return entry;
  });
  // Entries render one per line; don't leave blank lines behind.
  return { xml: filtered.replace(/^[ \t]*\n/gm, ""), removed };
}

const sitemapFiles = (distDir) =>
  readdirSync(distDir).filter(
    (name) => name === "sitemap.xml" || /^sitemap-\d+\.xml$/.test(name),
  );

if (import.meta.main) {
  const distDir = process.argv[2] ?? join(import.meta.dir, "..", "dist");
  let files;
  try {
    files = sitemapFiles(distDir);
  } catch {
    console.log(`strip-private-sitemap: no dist dir at ${distDir}, skipping`);
    process.exit(0);
  }
  if (files.length === 0) {
    console.log("strip-private-sitemap: no sitemap.xml, skipping");
    process.exit(0);
  }
  for (const file of files) {
    const path = join(distDir, file);
    const xml = readFileSync(path, "utf-8");
    const before = (xml.match(/<url>/g) ?? []).length;
    const { xml: stripped, removed } = stripSitemap(xml);
    const after = (stripped.match(/<url>/g) ?? []).length;
    if (removed.length > 0) {
      writeFileSync(path, stripped);
    }
    console.log(
       `strip-private-sitemap: ${file}: ${before} -> ${after} urls` +
         (removed.length > 0 ? ` (removed ${removed.join(", ")})` : "") +
         (added.length > 0 ? ` (added ${added.map((e) => e.match(/<loc>([^<]*)<\//)[1]).join(", ")})` : ""),
    );
  }
}
