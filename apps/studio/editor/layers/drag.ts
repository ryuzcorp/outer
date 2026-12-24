/** Dragging an element row to another place in the tree. */

import type { Place } from "areia/source";

import { holds, placeIn } from "./rows.ts";
import type { Row } from "./rows.ts";
import { ROW_HEIGHT } from "./row-view.tsx";

export interface Drop {
  /** The row under the pointer. */
  readonly index: number;
  readonly place: Place;
  readonly target: number;
}

export interface RowDrag {
  readonly scroll: HTMLElement;
  readonly rows: () => readonly Row[];
  /** Current source text, to tell shape divs from box containers. */
  readonly code: () => string;
  /** Where the dragged element starts now; null once it is gone. */
  readonly held: () => number | null;
  readonly over: (drop: Drop | null) => void;
  readonly done: (from: number, drop: Drop) => void;
}

export interface RowDragging {
  /** The rows changed under the pointer: find the drop again. */
  readonly refresh: () => void;
}

/** The list scrolls while the pointer moves at either edge. */
const nudgeScroll = (scroll: HTMLElement, y: number): void => {
  const rect = scroll.getBoundingClientRect();

  if (y < rect.top + ROW_HEIGHT / 2) {
    scroll.scrollTop -= ROW_HEIGHT / 2;
  } else if (y > rect.bottom - ROW_HEIGHT / 2) {
    scroll.scrollTop += ROW_HEIGHT / 2;
  }
};

const dropAt = (drag: RowDrag, y: number): Drop | null => {
  const { scroll } = drag;
  const rect = scroll.getBoundingClientRect();
  const held = drag.held();
  // Found again each time: others may have edited the file meanwhile.
  const dragged = drag.rows().find((row) => row.kind === "layer" && row.layer.start === held);

  const offset = y - rect.top + scroll.scrollTop;
  const index = Math.floor(offset / ROW_HEIGHT);
  const row = drag.rows()[index];

  // An element never moves into itself.
  if (row?.kind !== "layer" || dragged?.kind !== "layer" || holds(dragged.layer, row.layer.start)) {
    return null;
  }

  return {
    index,
    place: placeIn(row.layer, offset / ROW_HEIGHT - index, drag.code()),
    target: row.layer.start,
  };
};

/** Follow the pointer from a press on an element's row until it lets go. */
export const startRowDrag = (event: PointerEvent, row: Row, drag: RowDrag): RowDragging | null => {
  if (event.button !== 0 || row.kind !== "layer" || row.layer.locked !== undefined) {
    return null;
  }

  const abort = new AbortController();
  const { signal } = abort;
  let moved = false;
  let pointerY = event.clientY;

  const end = (): void => {
    drag.over(null);
    abort.abort();
  };

  window.addEventListener(
    "pointermove",
    (move: PointerEvent) => {
      moved ||= Math.abs(move.clientX - event.clientX) + Math.abs(move.clientY - event.clientY) > 4;

      if (moved) {
        pointerY = move.clientY;
        nudgeScroll(drag.scroll, pointerY);
        drag.over(dropAt(drag, pointerY));
      }
    },
    { signal },
  );
  window.addEventListener(
    "pointerup",
    (up: PointerEvent) => {
      const drop = moved ? dropAt(drag, up.clientY) : null;
      const from = drag.held();
      end();

      if (drop && from !== null) {
        drag.done(from, drop);
      }
    },
    { signal },
  );
  window.addEventListener(
    "keydown",
    (key: KeyboardEvent) => {
      if (key.key === "Escape") {
        key.preventDefault();
        key.stopPropagation();
        end();
      }
    },
    { capture: true, signal },
  );

  return {
    refresh: () => {
      if (moved && !signal.aborted) {
        drag.over(dropAt(drag, pointerY));
      }
    },
  };
};
