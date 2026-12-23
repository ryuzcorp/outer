import type { ProjectFiles } from "areia/project";
import { createWebsite } from "areia/website";
import { strToU8, zipSync } from "fflate";

const README = `# A website made with Areia

Run \`bun install\`, then \`bun run dev\`. \`bun run build\` makes the production version.

Your components are in \`pages/_site\`.
`;

/** The website's code as a project of its own, inside `folder`. */
export const websiteZip = async (files: ProjectFiles, folder: string): Promise<Blob> => {
  const { template } = await import("./template.ts");
  const { deletes, writes } = createWebsite(files);
  const project = new Map([...template, ...writes, ["README.md", README]]);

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
