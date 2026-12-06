// One D1 grid cell: NULL badge, empty-string marker, relative-time title
// for timestamps, monospace for ids/numbers, truncation and a hover copy
// button. Read-only — the row editor owns editing. Ported from Noite's
// `lib/storage/d1/cells.tsx` (noite@58a977a); redaction is gone
// (owner-only console).

import * as stylex from "@stylexjs/stylex";
import { badge } from "coatx/badge";
import { button } from "coatx/button";

import { CopyButton, timeAgo } from "../../common.tsx";
import { ui, x } from "../../ui.stylex.ts";
import { formatDateTime } from "../shared.tsx";
import type { D1Cell } from "./types.ts";
import { parseTimestamp } from "./d1-values.ts";

const NUMERIC_TYPE_RE = /int|numeric|decimal|double|float|real/iu;
const NUMERIC_VALUE_RE = /^-?\d+(?:\.\d+)?$/u;

const s = stylex.create({
  // Wide values truncate at 20rem instead of stretching the grid.
  value: {
    maxWidth: "20rem",
  },
  // The copy affordance rests at rest opacity and fills on hover/focus.
  // (daisy hid it until row hover via group-hover, which has no StyleX
  // spelling and leaves touch users with nothing to discover.)
  copy: {
    opacity: 0.55,
    ":hover": {
      opacity: 1,
    },
    ":focus-visible": {
      opacity: 1,
    },
  },
});

/** Monospace for id-shaped columns and numeric values. */
export const isMonoCell = (
  columnName: string,
  columnType: string,
  value: string,
): boolean =>
  NUMERIC_TYPE_RE.test(columnType) ||
  /(?:^|_)id$/iu.test(columnName) ||
  NUMERIC_VALUE_RE.test(value);

export const CellValue = ({
  cell,
  columnName,
  columnType,
  timestamp,
}: {
  cell: D1Cell;
  columnName: string;
  columnType: string;
  /** Show a viewer-local hint in the title (column looks like a timestamp). */
  timestamp: boolean;
}) => {
  if (cell === null) {
    return (
      <span class={badge({ variant: "secondary" })}>NULL</span>
    );
  }

  if (cell === "") {
    return (
      <span
        class={x(ui.textXs, ui.italic, ui.opacity40)}
        title="empty string"
      >
        {`""`}
      </span>
    );
  }

  const date = timestamp ? parseTimestamp(cell) : null;

  const title =
    date === null ? cell : `${formatDateTime(date)} · ${timeAgo(date.getTime())}`;

  const mono = isMonoCell(columnName, columnType, cell);

  return (
    <span class={x(ui.flexRow, ui.minW0, ui.itemsCenter, ui.gap1)}>
      <span
        class={`${x(ui.block, ui.truncate, s.value, mono ? ui.fontMono : ui.fontSans, mono ? ui.textXs : ui.textSm2)}`}
        title={title}
      >
        {cell}
      </span>
      <CopyButton
        class={`${button({ variant: "ghost", size: "iconSm" })} ${x(ui.shrink0, s.copy)}`}
        label={`Copy ${columnName}`}
        value={cell}
      />
    </span>
  );
};
