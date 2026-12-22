// Strip private app routes from Blume's generated sitemap files.
//
// Blume lists every static custom `.astro` page in the sitemap and offers no
// exclusion knob (`seo.sitemap` is on/off plus hreflang alternates). The
// console pages live in apps/dashboard now, so the website build no longer
// emits them — but the prefix strip stays as a guard (and still adds the
// locale landings below). This runs after `blume build` (see package.json
// `build` and docker/Dockerfile) and drops the private `<url>` entries in
// place. Matching is segment-aware, so a docs page like
// `/get-started/console-tour` stays while `/console/app` goes.

import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

// Route prefixes no crawler may index. A sitemap entry is private when its
// path equals a prefix or lives under it (`/console` covers `/console/app`
// and any future console subpage, but not `/console-tour`).
export const PRIVATE_PREFIXES = ["/console"];
// Locale landings Blume leaves out of the sitemap. The custom `/pl` and
// `/es` landings never appear as `<url>` entries (unlike `/`), so add them
// here in the same bare style as `/` (no lastmod).
export const LANDING_PATHS = ["/pl", "/es"];

const isPrivatePath = (path) =>
  PRIVATE_PREFIXES.some((prefix) => path === prefix || path.startsWith(`${prefix}/`));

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
// Add the locale landing `<url>` entries Blume omits, right after `/` so
// the landings stay together. Returns the updated document plus the added
// locations for the build log. Idempotent: entries already present (or a
// changed home entry) are left alone.
export function ensureLandingUrls(xml) {
  const added = [];
  for (const path of LANDING_PATHS) {
    if (!xml.includes(`<loc>https://outer.now${path}</loc>`)) {
      added.push(`  <url><loc>https://outer.now${path}</loc></url>`);
    }
  }
  if (added.length === 0) {
    return { xml, added };
  }
  const home = "  <url><loc>https://outer.now/</loc></url>";
  if (xml.includes(home)) {
    return { xml: xml.replace(home, `${home}\n${added.join("\n")}`), added };
  }
  return { xml: `${added.join("\n")}\n${xml}`, added };
}

const sitemapFiles = (distDir) =>
  readdirSync(distDir).filter((name) => name === "sitemap.xml" || /^sitemap-\d+\.xml$/.test(name));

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
    const { xml: final, added } = ensureLandingUrls(stripped);
    const after = (final.match(/<url>/g) ?? []).length;
    if (removed.length > 0 || added.length > 0) {
      writeFileSync(path, final);
    }
    console.log(
      `strip-private-sitemap: ${file}: ${before} -> ${after} urls` +
        (removed.length > 0 ? ` (removed ${removed.join(", ")})` : "") +
        (added.length > 0
          ? ` (added ${added.map((e) => e.match(/<loc>([^<]*)<\//)[1]).join(", ")})`
          : ""),
    );
  }
}
