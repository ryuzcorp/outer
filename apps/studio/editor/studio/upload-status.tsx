/** What the insert bar shows while files are on their way. */

import * as stylex from "@stylexjs/stylex";
import { colors, shadows } from "coatx/tokens.stylex";

import type { UploadJob } from "./store.ts";

const styles = stylex.create({
  /** The calm note while files hover over bare canvas: drop them on an artboard. */
  dropNote: {
    backgroundColor: colors.card,
    borderColor: colors.border,
    borderRadius: 999,
    borderStyle: "solid",
    borderWidth: 1,
    boxShadow: shadows.md,
    color: colors.mutedForeground,
    fontSize: 13,
    left: "50%",
    padding: "8px 16px",
    pointerEvents: "none",
    position: "absolute",
    top: "38%",
    transform: "translateX(-50%)",
    whiteSpace: "nowrap",
    zIndex: 12,
  },
  /** Upload progress above the insert bar. */
  uploadsWrap: {
    bottom: 64,
    left: "50%",
    position: "absolute",
    transform: "translateX(-50%)",
    zIndex: 11,
  },
  bar: {
    backgroundColor: colors.card,
    borderColor: colors.border,
    borderRadius: 8,
    borderStyle: "solid",
    borderWidth: 1,
    boxShadow: shadows.md,
    display: "flex",
    flexDirection: "column",
    gap: 6,
    padding: "8px 12px",
  },
  done: { color: colors.mutedForeground, fontSize: 12 },
  name: {
    fontSize: 12,
    maxWidth: 220,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
  row: { alignItems: "center", display: "flex", gap: 8 },
  track: {
    backgroundColor: colors.muted,
    borderRadius: 3,
    height: 6,
    overflow: "hidden",
    width: 120,
  },
  fill: { backgroundColor: colors.primary, display: "block", height: "100%" },
});

const percent = (job: UploadJob): number =>
  job.total === 0 ? 100 : Math.min(100, Math.round((job.loaded / job.total) * 100));

/** The calm note while files hover over bare canvas, and the upload progress. */
export const StageStatus = ({
  uploads,
  dragging,
  backed,
}: {
  readonly uploads: readonly UploadJob[];
  readonly dragging: boolean;
  readonly backed: boolean;
}) => (
  <>
    {dragging && !backed ? (
      <div {...stylex.attrs(styles.dropNote)}>Drop it on an artboard to add it.</div>
    ) : null}
    {backed ? null : (
      <div {...stylex.attrs(styles.uploadsWrap)}>
        <UploadStatus uploads={uploads} />
      </div>
    )}
  </>
);

export const UploadStatus = ({ uploads }: { readonly uploads: readonly UploadJob[] }) => {
  // Finished ones show for a breath, then the store drops them.
  const shown = uploads.slice(-4);

  if (shown.length === 0) {
    return null;
  }

  return (
    <div {...stylex.attrs(styles.bar)} data-uploads="" role="status">
      {shown.map((job) => (
        <div {...stylex.attrs(styles.row)} key={job.id}>
          <span {...stylex.attrs(styles.name, job.done && styles.done)} title={job.name}>
            {job.name}
          </span>
          {job.done ? null : (
            <span {...stylex.attrs(styles.track)}>
              <span {...stylex.attrs(styles.fill)} style={{ width: `${String(percent(job))}%` }} />
            </span>
          )}
          <span {...stylex.attrs(styles.done)}>
            {job.done ? "Added" : `${String(percent(job))}%`}
          </span>
        </div>
      ))}
    </div>
  );
};
