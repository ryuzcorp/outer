import { AreiaError } from "areia/error";
import { badWindowsSegment } from "areia/live";
import type { ProjectFiles } from "areia/project";
import { createWebsite, websitePages } from "areia/website";
import type { PageArtboard } from "areia/website";
import { strToU8, zipSync } from "fflate";

const README = `# A website made with Outer Studio

Run \`bun install\`, then \`bun run dev\`. \`bun run build\` makes the production version.

Each page is \`pages/<address>/index.tsx\`. Your components are in \`pages/_site\`.
`;

/**
 * The template's settings, for a site made from a canvas: it has no tests yet,
 * and the person's own components keep the style they were written in.
 */
const siteConfig = (config: string): string =>
  config
    .replaceAll('ignorePatterns: ["dist"', 'ignorePatterns: ["pages/_site", "dist"')
    .replace("test: {\n", "test: {\n    passWithNoTests: true,\n");

/** The website's code as a project of its own, inside `folder`. */
export const websiteZip = async (
  files: ProjectFiles,
  artboards: readonly PageArtboard[],
  folder: string,
): Promise<Blob> => {
  // A page is a folder of the same name, which a ZIP unpacked on Windows
  // cannot create for a device name.
  for (const { name, path } of websitePages(artboards).pages) {
    if (path !== "/" && path.slice(1).split("/").some(badWindowsSegment)) {
      throw new AreiaError(
        "VALUE_INVALID",
        `"${name}" has the address ${path}, which Windows cannot keep as a folder. Give it another address to download the ZIP.`,
      );
    }
  }

  const { template } = await import("./template.ts");
  const { deletes, writes } = createWebsite(files, artboards);

  const project = new Map([
    ...template,
    ...writes,
    ["README.md", README],
    ["vite.config.ts", siteConfig(template.get("vite.config.ts") ?? "")],
  ]);

  for (const path of deletes) {
    project.delete(path);
  }

  const zip = zipSync(
    Object.fromEntries(
      [...project].map(([path, content]) => [
        `${folder}/${path}`,
        content instanceof Uint8Array ? content : strToU8(content),
      ]),
    ),
  );

  return new Blob([zip], { type: "application/zip" });
};
