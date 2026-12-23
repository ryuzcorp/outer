import { readFile, readdir } from "node:fs/promises";
import path from "node:path";

import { isTextFile } from "../src/project.ts";
import type { ProjectFiles } from "../src/project.ts";

/** Load a folder under `examples/` the way the editor holds a project. */
export const readExample = async (name: string): Promise<ProjectFiles> => {
  const root = path.join(import.meta.dirname, "../examples", name);
  const entries = await readdir(root, { recursive: true, withFileTypes: true });

  return new Map(
    await Promise.all(
      entries
        .filter((entry) => entry.isFile())
        .map(async (entry) => {
          const file = path.join(entry.parentPath, entry.name);
          const bytes = await readFile(file);
          const name_ = path.relative(root, file).replaceAll(path.sep, "/");

          return [
            name_,
            isTextFile(name_) ? bytes.toString("utf-8") : new Uint8Array(bytes),
          ] as const;
        }),
    ),
  );
};
