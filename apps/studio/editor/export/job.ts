/** One export at a time in a panel: its progress, its end, and stopping it. */

import { atom, watch } from "ilha";

import { ExportError } from "./errors.ts";
import { stopWhenHidden } from "./frame.ts";

/** How a run ends when it works. */
export interface Outcome {
  readonly message: string;
  /** Where the result lives, when it is online. */
  readonly link?: string;
}

export type JobState =
  | { readonly state: "idle" }
  | {
      readonly state: "working";
      /** What is happening while there are no frames to count. */
      readonly status: string | null;
      readonly done: number;
      /** Null until there are frames to count. */
      readonly total: number | null;
    }
  | ({ readonly state: "done" } & Outcome)
  | { readonly state: "failed"; readonly message: string };

export interface Task {
  readonly signal: AbortSignal;
  readonly progress: (done: number, total: number) => void;
  readonly status: (text: string) => void;
}

interface Running {
  controller: AbortController | null;
}

const FAILED = "The export failed. Try again.";

/**
 * `painted` work is drawn by the browser, so hiding the tab stops it.
 * `onBusy` hears when a run starts and ends.
 */
export const useJob = (onBusy: (busy: boolean) => void, painted: boolean) => {
  const state = atom<JobState>({ state: "idle" });
  const running = atom.lazy((): Running => ({ controller: null }), { snapshot: false });

  // Closing the dialog unmounts the panel, which stops what it started.
  watch.once(() => () => running().controller?.abort());

  return {
    cancel: (): void => running().controller?.abort(),
    run: async (work: (task: Task) => Promise<Outcome>): Promise<void> => {
      const controller = new AbortController();
      running().controller = controller;
      const unwatch = painted ? stopWhenHidden(controller) : null;
      state.set({ done: 0, state: "working", status: null, total: null });
      onBusy(true);

      try {
        const outcome = await work({
          progress: (done, total) => state.set({ done, state: "working", status: null, total }),
          signal: controller.signal,
          status: (text) => state.set({ done: 0, state: "working", status: text, total: null }),
        });

        state.set({ ...outcome, state: "done" });
      } catch (error) {
        // A plain cancel needs no words; being stopped by a hidden tab does.
        if (controller.signal.aborted && !(controller.signal.reason instanceof ExportError)) {
          state.set({ state: "idle" });
        } else {
          state.set({
            message: error instanceof ExportError ? error.message : FAILED,
            state: "failed",
          });
        }
      } finally {
        unwatch?.();
        onBusy(false);
      }
    },
    state,
  };
};
