import { MAX_IDEMPOTENT_ANSWERS } from "./limits.ts";
import type { ProjectStore, StoredAnswer, StoredDocument } from "./store.ts";

/**
 * In-memory project storage, for tests. The worker persists through
 * DurableStore; nothing else in the server writes to disk. The optional
 * value cap models the runtime's per-value limit: the chaos proof runs
 * capped, so any flow writing past it fails loudly instead of corrupting.
 */
interface MemorySpace {
  snapshotState: string | null;
  snapshotClock: number;
  snapshotAnswers: StoredAnswer[];
  updates: { answer: StoredAnswer | null; update: string }[];
  appends: number;
}

export class MemoryStore {
  private readonly spaces = new Map<string, MemorySpace>();
  private readonly maxValueChars: number | undefined;

  constructor(options: { maxValueChars?: number } = {}) {
    this.maxValueChars = options.maxValueChars;
  }

  /**
   * The store slice serving `name`: like DurableStore, one store serves
   * one project name, so two names sharing a backing never read or
   * overwrite each other.
   */
  fork(name: string): ProjectStore {
    let space = this.spaces.get(name);

    if (space === undefined) {
      space = {
        appends: 0,
        snapshotAnswers: [],
        snapshotClock: 0,
        snapshotState: null,
        updates: [],
      };
      this.spaces.set(name, space);
    }

    const slice = space;
    const cap = this.maxValueChars;

    return {
      append: (update: string, answer: StoredAnswer | null = null): Promise<void> => {
        if (cap !== undefined && update.length > cap) {
          throw new Error(`the log value holds ${update.length} characters, past the ${cap} limit`);
        }

        slice.updates.push({ answer, update });
        slice.appends += 1;

        return Promise.resolve();
      },
      load: (): Promise<StoredDocument> => {
        const log: string[] = [];

        const answers: StoredAnswer[] = [
          ...slice.snapshotAnswers,
          ...slice.updates.flatMap((entry) => (entry.answer === null ? [] : [entry.answer])),
        ].slice(-MAX_IDEMPOTENT_ANSWERS);

        for (const entry of slice.updates) {
          log.push(entry.update);
        }

        return Promise.resolve({
          answers,
          clock: slice.snapshotClock,
          log,
          state: slice.snapshotState,
        });
      },
      shouldSnapshot: (): boolean => slice.appends >= 50,
      snapshot: (state: string, clock: number, answers: readonly StoredAnswer[]): Promise<void> => {
        if (cap !== undefined && state.length > cap) {
          throw new Error(`the snapshot holds ${state.length} characters, past the ${cap} limit`);
        }

        slice.snapshotState = state;
        slice.snapshotClock = clock;
        slice.snapshotAnswers = answers.slice(-MAX_IDEMPOTENT_ANSWERS);
        slice.updates.length = 0;
        slice.appends = 0;

        return Promise.resolve();
      },
    };
  }
}
