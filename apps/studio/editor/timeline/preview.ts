/**
 * A drag shows its result before it is written: the live frame builds the
 * project with one file changed, and the document stays untouched.
 */
import { compileEntries } from "areia/compiler";
import type { ProjectFiles } from "areia/project";
import type { Artboard } from "areia/stage";

import type { FrameHost } from "../studio/frames.ts";
import { swallowRejection } from "../studio/frames.ts";

export interface Preview {
  readonly artboard: Artboard;
  readonly assets: ReadonlyMap<string, string>;
  /** Every artboard's file, so the build reuses everything unchanged. */
  readonly entries: readonly string[];
  readonly files: ProjectFiles;
  readonly time: number;
}

export const showPreview = (
  host: FrameHost,
  { artboard, assets, entries, files, time }: Preview,
): void => {
  // Failures surface through the host, like any other build of this board.
  host
    .want({
      artboard,
      assets,
      compiled: compileEntries(files, entries, { isolate: true }),
      conceal: null,
      time,
    })
    .catch(swallowRejection);
};
