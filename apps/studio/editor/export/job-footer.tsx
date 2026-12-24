/** Where a panel's export stands, and the buttons that drive it. */

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";

import type { JobState } from "./job.ts";
import { styles } from "./styles.ts";

export interface Action {
  readonly label: string;
  readonly onStart: () => void;
  readonly disabled?: boolean;
}

export const JobFooter = ({
  confirm,
  job,
  onCancel,
  primary,
  secondary,
}: {
  /** Shown apart from the others: it gives up something. */
  readonly confirm?: Action | null;
  readonly job: JobState;
  /** Leave out when the work cannot be taken back once sent. */
  readonly onCancel?: () => void;
  readonly primary: Action;
  readonly secondary?: Action | null;
}) => {
  const working = job.state === "working";
  let text: string | null = null;

  if (job.state === "working") {
    text =
      job.total === null
        ? (job.status ?? "Working…")
        : `Frame ${String(job.done)} of ${String(job.total)}`;
  } else if (job.state !== "idle") {
    text = job.message;
  }

  return (
    <>
      {job.state === "working" && job.total !== null ? (
        <progress
          {...stylex.attrs(styles.progress)}
          aria-label="Export progress"
          max={job.total}
          value={job.done}
        />
      ) : null}
      <p
        {...stylex.attrs(styles.status, job.state === "failed" && styles.failed)}
        data-export-status={job.state}
        role="status"
      >
        {text}
        {job.state === "done" && job.link !== undefined ? (
          <a href={job.link} rel="noreferrer" target="_blank" {...stylex.attrs(styles.link)}>
            {job.link}
          </a>
        ) : null}
      </p>
      {confirm === undefined || confirm === null ? null : (
        <button
          class={button({ size: "sm", variant: "destructive" })}
          onclick={() => confirm.onStart()}
          type="button"
        >
          {confirm.label}
        </button>
      )}
      <div {...stylex.attrs(styles.actions)}>
        {working && onCancel !== undefined ? (
          <button
            class={button({ size: "sm", variant: "outline" })}
            onclick={() => onCancel()}
            type="button"
          >
            Cancel
          </button>
        ) : null}
        {secondary === undefined || secondary === null ? null : (
          <button
            class={button({ disabled: working, size: "sm", variant: "outline" })}
            disabled={working || secondary.disabled === true}
            onclick={() => secondary.onStart()}
            type="button"
          >
            {secondary.label}
          </button>
        )}
        <button
          class={button({ disabled: working || primary.disabled === true, size: "sm" })}
          disabled={working || primary.disabled === true}
          onclick={() => primary.onStart()}
          type="button"
        >
          {primary.label}
        </button>
      </div>
    </>
  );
};
