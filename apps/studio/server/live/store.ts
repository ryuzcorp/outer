/**
 * How a LiveProject survives a restart: every applied update appends to a
 * log, and every SNAPSHOT_EVERY updates the whole document snapshots. A
 * restart loads the snapshot and replays the log. Updates are idempotent,
 * so replaying one twice after a crash mid-snapshot is harmless: the order
 * of snapshot-then-delete needs no care.
 */
/**
 * One idempotent agent answer, remembered by retry key: a retry after an
 * eviction answers from storage instead of applying twice. Compact on
 * purpose: no update and no file text, so 200 answers stay tiny while the
 * log value carries the update itself. A replay says "already applied as
 * update N" and returns an empty Yjs update.
 */
export interface StoredAnswer {
  readonly op: string;
  readonly key: string;
  readonly args: string;
  readonly version: number;
}

export interface StoredDocument {
  /** The whole document as one coded update, or null for a new project. */
  readonly state: string | null;
  /** Updates applied when the snapshot was written. */
  readonly clock: number;
  /** Coded updates applied since the snapshot, oldest first. */
  readonly log: readonly string[];
  /** The last idempotent agent answers, oldest first, bounded by the store. */
  readonly answers: readonly StoredAnswer[];
}

/** What the pool keeps per project between restarts. */
export interface ProjectStore {
  readonly load: () => Promise<StoredDocument>;
  /**
   * Persist one adopted update together with the agent answer it earned, in
   * a single value: both exist or neither does, so a crash can never tell
   * an agent "applied" while its change is lost, and a bounded answer can
   * never blow past the per-value limit the way a file-sized answer did.
   */
  readonly append: (update: string, answer: StoredAnswer | null) => Promise<void>;
  /** True after enough appends that a snapshot is worth the rewrite. */
  readonly shouldSnapshot: () => boolean;
  readonly snapshot: (
    state: string,
    clock: number,
    answers: readonly StoredAnswer[],
  ) => Promise<void>;
}
