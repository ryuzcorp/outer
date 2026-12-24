/**
 * Pointer gestures on the timeline. The pointer is captured, so a release
 * over an artboard's frame still arrives here.
 */
import type { Timing } from "areia/source";

import { dragTiming } from "./model.ts";
import type { Row } from "./model.ts";

/** How near a dragged edge must come to snap, and a press to count as a drag. */
const SNAP_PIXELS = 6;
const DRAG_PIXELS = 3;

/** Ends a gesture, keeping what it did or not; only the first call counts. */
export type Finish = (commit: boolean) => void;

/** Follow the pointer until it lifts; Escape gives up. */
export const followPointer = (
  event: PointerEvent,
  move: (event: PointerEvent) => void,
  done?: Finish,
): Finish => {
  if (event.currentTarget instanceof Element) {
    event.currentTarget.setPointerCapture(event.pointerId);
  }

  const controller = new AbortController();
  const { signal } = controller;

  const finish = (commit: boolean): void => {
    if (!signal.aborted) {
      controller.abort();
      done?.(commit);
    }
  };

  window.addEventListener("pointermove", move, { signal });
  window.addEventListener("pointerup", () => finish(true), { signal });
  window.addEventListener("pointercancel", () => finish(false), { signal });
  window.addEventListener(
    "keydown",
    (key) => {
      if (key.key === "Escape") {
        key.preventDefault();
        finish(false);
      }
    },
    { capture: true, signal },
  );

  return finish;
};

export interface BarGesture {
  readonly row: Row;
  readonly mode: "move" | "resize";
  /** Pixels per ms for the whole gesture. */
  readonly zoom: number;
  readonly scroller: HTMLElement | null;
  /** Where the bar is drawn to end; an open clip has no end of its own. */
  readonly drawnEnd: number;
  readonly targets: readonly number[];
  /** Each new timing the pointer asks for. */
  readonly change: (timing: Timing) => void;
  /** The last one asked for, null after a plain click. */
  readonly finish: (timing: Timing | null, commit: boolean) => void;
}

export const followBar = (
  event: PointerEvent,
  { change, drawnEnd, finish, mode, row, scroller, targets, zoom }: BarGesture,
): Finish => {
  const x = event.clientX;
  const left = scroller?.scrollLeft ?? 0;
  let latest: Timing | null = null;

  return followPointer(
    event,
    (next) => {
      const moved = next.clientX - x + (scroller?.scrollLeft ?? 0) - left;

      if (latest === null && Math.abs(moved) < DRAG_PIXELS) {
        return;
      }

      const timing = dragTiming(
        row,
        mode,
        moved / zoom,
        next.altKey ? null : { targets, threshold: SNAP_PIXELS / zoom },
        drawnEnd,
      );

      const same =
        latest !== null && latest.delay === timing.delay && latest.duration === timing.duration;

      latest = timing;

      if (!same) {
        change(timing);
      }
    },
    (commit) => finish(latest, commit),
  );
};
