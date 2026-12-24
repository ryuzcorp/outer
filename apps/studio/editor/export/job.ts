/** One export at a time in a panel: its progress, its end, and stopping it. */

import { atom, watch } from "ilha";

import { ExportError } from "./errors.ts";
import { stopWhenHidden } from "./frame.ts";

export type JobState =
  | { readonly state: "idle" }
  /** `total` is null until there are frames to count. */
  | { readonly state: "working"; readonly done: number; readonly total: number | null }
  | { readonly state: "done"; readonly message: string }
  | { readonly state: "failed"; readonly message: string };

export interface Task {
  readonly signal: AbortSignal;
  readonly progress: (done: number, total: number) => void;
}

interface Running {
  controller: AbortController | null;
}

const FAILED = "The export failed. Try again.";

/**
 * `work` resolves with the sentence to show when it is done. `onBusy` hears
 * when a run starts and ends.
 */
export const useJob = (onBusy: (busy: boolean) => void) => {
  const state = atom<JobState>({ state: "idle" });
  const running = atom.lazy((): Running => ({ controller: null }), { snapshot: false });

  // Closing the dialog unmounts the panel, which stops what it started.
  watch.once(() => () => running().controller?.abort());

  return {
    cancel: (): void => running().controller?.abort(),
    run: async (work: (task: Task) => Promise<string>): Promise<void> => {
      const controller = new AbortController();
      running().controller = controller;
      const unwatch = stopWhenHidden(controller);
      state.set({ done: 0, state: "working", total: null });
      onBusy(true);

      try {
        const message = await work({
          progress: (done, total) => state.set({ done, state: "working", total }),
          signal: controller.signal,
        });

        state.set({ message, state: "done" });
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
        unwatch();
        onBusy(false);
      }
    },
    state,
  };
};
