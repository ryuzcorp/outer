/** The tree's keyboard, as the accessibility tree pattern has it. */

import type { Row } from "./rows.ts";

export type TreeKey =
  | { readonly do: "show"; readonly index: number }
  | { readonly do: "open"; readonly row: Row; readonly open: boolean }
  | { readonly do: "choose"; readonly row: Row }
  | { readonly do: "rename"; readonly row: Row }
  | { readonly do: "step"; readonly row: Row; readonly by: -1 | 1 }
  /** Without an active row there is nothing to remove, which is worth saying. */
  | { readonly do: "remove"; readonly row: Row | null };

const branch = (key: string, row: Row, index: number): TreeKey | null => {
  if (key === "ArrowRight") {
    if (row.expanded === false) {
      return { do: "open", open: true, row };
    }

    return row.expanded === true ? { do: "show", index: index + 1 } : null;
  }

  if (row.expanded === true) {
    return { do: "open", open: false, row };
  }

  return row.parent === -1 ? null : { do: "show", index: row.parent };
};

/** Alt with an arrow steps an element past its sibling. */
const altKey = (key: string, row: Row | null): TreeKey | null =>
  row?.kind === "layer" && (key === "ArrowUp" || key === "ArrowDown")
    ? { by: key === "ArrowUp" ? -1 : 1, do: "step", row }
    : null;

/** The row a key moves to from `active`, or from none to `home`. */
const target = (key: string, count: number, active: number, home: number): number | null => {
  switch (key) {
    case "ArrowUp": {
      return active === -1 ? home : Math.max(0, active - 1);
    }

    case "ArrowDown": {
      return active === -1 ? home : Math.min(count - 1, active + 1);
    }

    case "Home": {
      return 0;
    }

    case "End": {
      return count - 1;
    }

    default: {
      return null;
    }
  }
};

/**
 * What a key asks for with the row at `active` holding the keys, or -1 for
 * none: then the arrows go to the row at `home`. Null when the key is not the
 * tree's.
 */
export const treeKey = (
  event: KeyboardEvent,
  rows: readonly Row[],
  active: number,
  home: number,
): TreeKey | null => {
  const { key } = event;
  const row = rows[active] ?? null;

  if (event.ctrlKey || event.metaKey) {
    return null;
  }

  if (event.altKey) {
    return altKey(key, row);
  }

  const index = target(key, rows.length, active, home);

  if (index !== null) {
    return { do: "show", index };
  }

  switch (key) {
    case "ArrowRight":
    case "ArrowLeft": {
      return row && branch(key, row, active);
    }

    case "Enter":
    case " ": {
      return row && { do: "choose", row };
    }

    case "F2": {
      return row?.kind === "artboard" ? { do: "rename", row } : null;
    }

    case "Delete":
    case "Backspace": {
      return { do: "remove", row };
    }

    default: {
      return null;
    }
  }
};
