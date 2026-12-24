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
  readonly over: (drop: Drop | null) => void;
  readonly done: (drop: Drop) => void;
}

const dropAt = (drag: RowDrag, dragged: Row & { kind: "layer" }, y: number): Drop | null => {
  const { scroll } = drag;
  const rect = scroll.getBoundingClientRect();

  // The list scrolls while the pointer rests at either edge.
  if (y < rect.top + ROW_HEIGHT / 2) {
    scroll.scrollTop -= ROW_HEIGHT / 2;
  } else if (y > rect.bottom - ROW_HEIGHT / 2) {
    scroll.scrollTop += ROW_HEIGHT / 2;
  }

  const offset = y - rect.top + scroll.scrollTop;
  const index = Math.floor(offset / ROW_HEIGHT);
  const row = drag.rows()[index];

  // An element never moves into itself.
  if (row?.kind !== "layer" || holds(dragged.layer, row.layer.start)) {
    return null;
  }

  return {
    index,
    place: placeIn(row.layer, offset / ROW_HEIGHT - index),
    target: row.layer.start,
  };
};

/** Follow the pointer from a press on an element's row until it lets go. */
export const startRowDrag = (event: PointerEvent, row: Row, drag: RowDrag): void => {
  if (event.button !== 0 || row.kind !== "layer" || row.layer.locked !== undefined) {
    return;
  }

  const abort = new AbortController();
  const { signal } = abort;
  let drop: Drop | null = null;
  let moved = false;

  const end = (): void => {
    drag.over(null);
    abort.abort();
  };

  window.addEventListener(
    "pointermove",
    (move: PointerEvent) => {
      moved ||= Math.abs(move.clientX - event.clientX) + Math.abs(move.clientY - event.clientY) > 4;

      if (moved) {
        drop = dropAt(drag, row, move.clientY);
        drag.over(drop);
      }
    },
    { signal },
  );
  window.addEventListener(
    "pointerup",
    () => {
      end();

      if (drop) {
        drag.done(drop);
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
};
