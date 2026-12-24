/** The tree's keyboard, as the accessibility tree pattern has it. */

import type { Row } from "./rows.ts";

export type TreeKey =
  | { readonly do: "focus"; readonly index: number }
  | { readonly do: "open" }
  | { readonly do: "close" }
  | { readonly do: "choose" }
  | { readonly do: "rename" }
  | { readonly do: "step"; readonly by: -1 | 1 }
  | { readonly do: "remove" };

const arrow = (key: string, row: Row, index: number): TreeKey | null => {
  if (key === "ArrowRight") {
    if (row.expanded === false) {
      return { do: "open" };
    }

    return row.expanded === true ? { do: "focus", index: index + 1 } : null;
  }

  if (row.expanded === true) {
    return { do: "close" };
  }

  return row.parent === -1 ? null : { do: "focus", index: row.parent };
};

/** What a key on the row at `index` asks for; null when it is not the tree's. */
export const treeKey = (
  event: KeyboardEvent,
  row: Row,
  index: number,
  count: number,
): TreeKey | null => {
  const { key } = event;

  if (event.ctrlKey || event.metaKey) {
    return null;
  }

  if (event.altKey) {
    if (key !== "ArrowUp" && key !== "ArrowDown") {
      return null;
    }

    return { by: key === "ArrowUp" ? -1 : 1, do: "step" };
  }

  switch (key) {
    case "ArrowUp": {
      return { do: "focus", index: Math.max(0, index - 1) };
    }

    case "ArrowDown": {
      return { do: "focus", index: Math.min(count - 1, index + 1) };
    }

    case "Home": {
      return { do: "focus", index: 0 };
    }

    case "End": {
      return { do: "focus", index: count - 1 };
    }

    case "ArrowRight":
    case "ArrowLeft": {
      return arrow(key, row, index);
    }

    case "Enter":
    case " ": {
      return { do: "choose" };
    }

    case "F2": {
      return row.kind === "artboard" ? { do: "rename" } : null;
    }

    case "Delete":
    case "Backspace": {
      return { do: "remove" };
    }

    default: {
      return null;
    }
  }
};
