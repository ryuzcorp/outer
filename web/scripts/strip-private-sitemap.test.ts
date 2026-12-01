import { describe, expect, test } from "bun:test";
import { stripSitemap } from "./strip-private-sitemap.mjs";

const url = (loc: string, extra = "") =>
  `  <url><loc>${loc}</loc>${extra}</url>`;

const doc = (urls: string[]) =>
  `<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n${urls.join("\n")}\n</urlset>\n`;

describe("stripSitemap", () => {
  test("removes /console and its subpages, keeps everything else", () => {
    const { xml, removed } = stripSitemap(
      doc([
        url("https://outer.now/"),
        url("https://outer.now/console"),
        url("https://outer.now/console/app"),
        url("https://outer.now/get-started/console-tour"),
        url("https://outer.now/docs"),
      ]),
    );
    expect(removed).toEqual([
      "https://outer.now/console",
      "https://outer.now/console/app",
    ]);
    expect(xml).not.toContain("outer.now/console<");
    expect(xml).not.toContain("outer.now/console/app");
    expect(xml).toContain("outer.now/get-started/console-tour");
    expect(xml).toContain("outer.now/docs");
    expect(xml.match(/<url>/g)).toHaveLength(3);
  });

  test("leaves a sitemap without private routes byte-identical", () => {
    const input = doc([
      url("https://outer.now/"),
      url("https://outer.now/docs"),
    ]);
    const { xml, removed } = stripSitemap(input);
    expect(removed).toEqual([]);
    expect(xml).toBe(input);
  });
});
