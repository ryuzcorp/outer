/**
 * Arranging one element on the canvas: dragging it among its siblings, moving
 * it by left and top when it is positioned, and resizing it. The source is
 * written once, when the pointer lets go; until then only the card's marks
 * follow the pointer, so a drag costs no reload and is one undo step.
 */

import type { Place } from "areia/source";
import type { FrameBox } from "areia/stage";

/** What a gesture draws over its artboard, in artboard pixels. */
export interface Marks {
  /** Where the element would be, or the size it would get. */
  readonly ghost?: FrameBox;
  /** The line a dragged element would drop on. */
  readonly drop?: FrameBox;
  readonly label?: string;
}

export interface Sibling {
  readonly start: number;
  readonly box: FrameBox;
}

export type MovePlan =
  /** Positioned: the drag writes left and top. */
  | { readonly kind: "offset"; readonly left: number; readonly top: number }
  /** In the flow: the drag picks a place among the siblings. */
  | {
      readonly kind: "order";
      readonly siblings: readonly Sibling[];
      /** The parent lays them out side by side. */
      readonly row: boolean;
    };

export type Edge = "e" | "s" | "se";

export interface Gesture {
  /** True once the pointer travelled: the release is not a click. */
  readonly moved: () => boolean;
}

interface GestureInput {
  readonly event: PointerEvent;
  /** The artboard's on-screen rectangle and width, to read pointer positions. */
  readonly surface: DOMRect;
  readonly width: number;
  readonly box: FrameBox;
  readonly show: (marks: Marks | null) => void;
}

const LINE = 3;

/** Past this many screen pixels a press is a drag. */
const SLOP = 4;

interface Delta {
  readonly dx: number;
  readonly dy: number;
  /** The pointer, in artboard pixels. */
  readonly x: number;
  readonly y: number;
  readonly shift: boolean;
}

/** Follow the pointer until release; Escape drops the whole gesture. */
const track = (
  input: GestureInput,
  handlers: { readonly at: (delta: Delta) => void; readonly release: (delta: Delta) => void },
): Gesture => {
  const { event, surface } = input;
  const scale = input.width / surface.width;
  const abort = new AbortController();
  const { signal } = abort;
  let moved = false;
  let cancelled = false;

  const deltaOf = (pointer: PointerEvent): Delta => ({
    dx: (pointer.clientX - event.clientX) * scale,
    dy: (pointer.clientY - event.clientY) * scale,
    shift: pointer.shiftKey,
    x: (pointer.clientX - surface.left) * scale,
    y: (pointer.clientY - surface.top) * scale,
  });

  const end = (): void => {
    abort.abort();
    input.show(null);
  };

  window.addEventListener(
    "pointermove",
    (pointer: PointerEvent) => {
      moved ||=
        Math.abs(pointer.clientX - event.clientX) + Math.abs(pointer.clientY - event.clientY) >
        SLOP;

      if (moved && !cancelled) {
        handlers.at(deltaOf(pointer));
      }
    },
    { signal },
  );
  window.addEventListener(
    "pointerup",
    (pointer: PointerEvent) => {
      end();

      if (moved && !cancelled) {
        handlers.release(deltaOf(pointer));
      }
    },
    { signal },
  );
  window.addEventListener("pointercancel", end, { signal });
  window.addEventListener(
    "keydown",
    (key: KeyboardEvent) => {
      if (key.key === "Escape") {
        key.preventDefault();
        key.stopImmediatePropagation();
        cancelled = true;
        input.show(null);
      }
    },
    { capture: true, signal },
  );

  return { moved: () => moved };
};

const shifted = (box: FrameBox, dx: number, dy: number): FrameBox => ({
  height: box.height,
  width: box.width,
  x: box.x + dx,
  y: box.y + dy,
});

/** The sibling nearest the pointer, and which side of it the pointer is on. */
const dropBeside = (
  plan: MovePlan & { kind: "order" },
  start: number,
  x: number,
  y: number,
): { target: number; place: Place; line: FrameBox } | null => {
  let best: Sibling | null = null;
  let distance = Infinity;

  for (const sibling of plan.siblings) {
    const { box } = sibling;
    // Distance to the edges, not the middle: a wide sibling under the pointer
    // must beat a narrow one that merely has its middle closer.
    const dx = Math.max(box.x - x, 0, x - box.x - box.width);
    const dy = Math.max(box.y - y, 0, y - box.y - box.height);
    // Along the parent's direction counts most.
    const at = plan.row ? dx * 2 + dy : dy * 2 + dx;

    if (at < distance) {
      best = sibling;
      distance = at;
    }
  }

  // Over its own place: nothing changes.
  if (best === null || best.start === start) {
    return null;
  }

  const { box } = best;
  const before = plan.row ? x < box.x + box.width / 2 : y < box.y + box.height / 2;

  const line = plan.row
    ? {
        height: box.height,
        width: LINE,
        x: before ? box.x - LINE : box.x + box.width,
        y: box.y,
      }
    : {
        height: LINE,
        width: box.width,
        x: box.x,
        y: before ? box.y - LINE : box.y + box.height,
      };

  return { line, place: before ? "before" : "after", target: best.start };
};

export interface MoveCommit {
  readonly offset: (left: number, top: number) => void;
  readonly order: (target: number, place: Place) => void;
}

/**
 * Drag the element at `start`. The plan needs the frame to measure the
 * siblings, so it arrives a moment after the press; until then the drag only
 * shows where the element would go.
 */
export const dragElement = (
  input: GestureInput,
  start: number,
  plan: Promise<MovePlan | null>,
  commit: MoveCommit,
): Gesture => {
  let ready: MovePlan | null = null;
  let latest: Delta | null = null;

  const draw = (delta: Delta): void => {
    const ghost = shifted(input.box, delta.dx, delta.dy);

    if (ready?.kind === "order") {
      const drop = dropBeside(ready, start, delta.x, delta.y);
      input.show(drop ? { drop: drop.line, ghost } : { ghost });
    } else {
      input.show(
        ready?.kind === "offset"
          ? {
              ghost,
              label: `${String(Math.round(ready.left + delta.dx))}, ${String(Math.round(ready.top + delta.dy))}`,
            }
          : { ghost },
      );
    }
  };

  const release = (delta: Delta, known: MovePlan): void => {
    if (known.kind === "offset") {
      commit.offset(Math.round(known.left + delta.dx), Math.round(known.top + delta.dy));

      return;
    }

    const drop = dropBeside(known, start, delta.x, delta.y);

    if (drop) {
      commit.order(drop.target, drop.place);
    }
  };

  // Released before the plan arrived: it commits when it does.
  let waiting: Delta | null = null;

  void plan.then((known) => {
    ready = known;

    if (waiting && known) {
      release(waiting, known);
    } else if (latest) {
      draw(latest);
    }
  });

  return track(input, {
    at: (delta) => {
      latest = delta;
      draw(delta);
    },
    release: (delta) => {
      latest = null;

      if (ready) {
        release(delta, ready);
      } else {
        waiting = delta;
      }
    },
  });
};

/** Drag an edge or the corner; Shift keeps the proportions. */
export const resizeElement = (
  input: GestureInput,
  edge: Edge,
  commit: (size: { width?: number; height?: number }) => void,
): Gesture => {
  const { box } = input;

  const sizeOf = ({ dx, dy, shift }: Delta) => {
    let width = edge === "s" ? box.width : Math.max(1, box.width + dx);
    let height = edge === "e" ? box.height : Math.max(1, box.height + dy);

    if (shift && box.width > 0 && box.height > 0) {
      const ratio =
        edge === "s" || (edge === "se" && height / box.height > width / box.width)
          ? height / box.height
          : width / box.width;

      width = box.width * ratio;
      height = box.height * ratio;
    }

    return { both: shift, height: Math.round(height), width: Math.round(width) };
  };

  return track(input, {
    at: (delta) => {
      const { width, height } = sizeOf(delta);

      input.show({
        ghost: { height, width, x: box.x, y: box.y },
        label: `${String(width)} × ${String(height)}`,
      });
    },
    release: (delta) => {
      const { both, width, height } = sizeOf(delta);

      commit({
        ...(both || edge !== "s" ? { width } : null),
        ...(both || edge !== "e" ? { height } : null),
      });
    },
  });
};
