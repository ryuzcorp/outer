/** Where a panel's export stands, and the buttons that drive it. */

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";

import type { JobState } from "./job.ts";
import { styles } from "./styles.ts";

export const JobFooter = ({
  action,
  busy = "Drawing…",
  job,
  onCancel,
  onStart,
}: {
  readonly action: string;
  /** What is happening while there are no frames to count. */
  readonly busy?: string;
  readonly job: JobState;
  readonly onCancel: () => void;
  readonly onStart: () => void;
}) => {
  const working = job.state === "working";

  const progress =
    working && job.total !== null ? `Frame ${String(job.done)} of ${String(job.total)}` : busy;

  return (
    <>
      {working && job.total !== null ? (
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
        {job.state === "done" || job.state === "failed" ? job.message : null}
        {working ? progress : null}
      </p>
      <div {...stylex.attrs(styles.actions)}>
        {working ? (
          <button
            class={button({ size: "sm", variant: "outline" })}
            onclick={() => onCancel()}
            type="button"
          >
            Cancel
          </button>
        ) : null}
        <button
          class={button({ disabled: working, size: "sm" })}
          disabled={working}
          onclick={() => onStart()}
          type="button"
        >
          {action}
        </button>
      </div>
    </>
  );
};
