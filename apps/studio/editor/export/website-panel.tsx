/** The artboards that have an address, as a website. */

import * as stylex from "@stylexjs/stylex";
import { AreiaError } from "areia/error";
import type { ProjectFiles } from "areia/project";
import type { Artboard } from "areia/stage";
import { websitePages } from "areia/website";
import type { WebsitePages } from "areia/website";

import { websiteZip } from "../outer/zip.ts";
import { ExportError } from "./errors.ts";
import { download, fileName } from "./files.ts";
import { JobFooter } from "./job-footer.tsx";
import { useJob } from "./job.ts";
import { styles } from "./styles.ts";

/** The pages there would be, or why there is no website yet. */
type Plan = WebsitePages | { readonly problem: string };

const planned = (artboards: readonly Artboard[]): Plan => {
  try {
    return websitePages(artboards);
  } catch (error) {
    return {
      problem:
        error instanceof AreiaError ? error.message : "These artboards do not make a website.",
    };
  }
};

export const WebsitePanel = ({
  artboards,
  files,
  onBusy,
}: {
  readonly artboards: readonly Artboard[];
  readonly files: ProjectFiles;
  readonly onBusy: (busy: boolean) => void;
}) => {
  const job = useJob(onBusy);
  const plan = planned(artboards);

  if ("problem" in plan) {
    return (
      <p {...stylex.attrs(styles.note)} data-export-website="">
        {plan.problem}
      </p>
    );
  }

  const left = artboards.filter((board) => board.path === undefined).length;

  const zip = (): void => {
    // The front page names the download.
    const name = fileName(plan.pages.find(({ path }) => path === "/")?.name ?? "website", "zip");

    void job.run(async () => {
      try {
        download(await websiteZip(files, artboards, name.slice(0, -4)), name);
      } catch (error) {
        throw error instanceof AreiaError
          ? new ExportError(error.message, { cause: error })
          : error;
      }

      return `Saved ${name}.`;
    });
  };

  return (
    <div {...stylex.attrs(styles.panel)} data-export-website="">
      <ul aria-label="Pages" {...stylex.attrs(styles.pages)}>
        {plan.pages.map(({ name, path }) => (
          <li key={path} {...stylex.attrs(styles.page)}>
            <span {...stylex.attrs(styles.address)}>{path}</span>
            <span {...stylex.attrs(styles.pageName)}>{name}</span>
          </li>
        ))}
      </ul>
      {plan.note === null ? null : <p {...stylex.attrs(styles.note)}>{plan.note}</p>}
      {left === 0 ? null : (
        <p {...stylex.attrs(styles.note)}>
          {left === 1
            ? "1 artboard without an address stays out."
            : `${String(left)} artboards without an address stay out.`}
        </p>
      )}
      <JobFooter
        action="Download ZIP"
        busy="Packing the website…"
        job={job.state()}
        onCancel={job.cancel}
        onStart={zip}
      />
    </div>
  );
};
