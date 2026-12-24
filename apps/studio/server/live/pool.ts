import { LiveError } from "areia/live";
import type { CanvasOp, TransactionOrigin } from "areia/live";

import { updateCost } from "./budgets.ts";
import { LiveProject } from "./project.ts";
import type { AppliedUpdate } from "./project.ts";
import type { ProjectStore } from "./store.ts";

/**
 * One authoritative document per project, kept in memory and persisted
 * through its store. The pool serializes callers per project so two
 * updates never interleave: whoever applies second merges over the first
 * inside the Yjs document itself.
 */
interface PoolEntry {
  project: LiveProject;
  store: ProjectStore;
}

export interface AgentTextCall {
  readonly key: string;
  readonly file: string;
  readonly old: string;
  readonly next: string;
}

export interface AgentCreateCall {
  readonly key: string;
  readonly file: string;
  readonly text: string;
}

export interface AgentCanvasCall {
  readonly key: string;
  readonly ops: readonly CanvasOp[];
}

export class LivePool {
  private readonly projects = new Map<string, PoolEntry>();
  private readonly opening = new Map<string, Promise<PoolEntry>>();
  private readonly turns = new Map<string, Promise<unknown>>();
  private readonly stores: (name: string) => ProjectStore;
  private readonly budget: (name: string, tokens: number) => boolean;
  private readonly buried: (name: string) => Promise<boolean>;

  constructor(
    stores: (name: string) => ProjectStore,
    budget: (name: string, tokens: number) => boolean = () => true,
    buried: (name: string) => Promise<boolean> = () => Promise.resolve(false),
  ) {
    this.stores = stores;
    this.budget = budget;
    this.buried = buried;
  }

  /** Drop one project from memory: the next touch reloads or refuses. */
  forget(name: string): void {
    this.projects.delete(name);
    this.opening.delete(name);
    this.turns.delete(name);
  }

  /** Load the project or create it empty; concurrent opens share one load. */
  async project(name: string): Promise<LiveProject> {
    const entry = await this.entry(name);

    return entry.project;
  }

  /**
   * The project for a read: draws one token from the same project budget
   * the updates share, so unthrottled MCP reads cannot burn the room's
   * thread while a hostile collaborator writes. Over budget throws a
   * retryable refusal instead of answering.
   */
  async read(name: string): Promise<LiveProject> {
    this.takeBudget(name, 1);
    const entry = await this.entry(name);

    return entry.project;
  }

  /** Spend `tokens` from the project budget, or throw a retryable refusal. */
  private takeBudget(name: string, tokens: number): void {
    if (!this.budget(name, tokens)) {
      throw new LiveError(
        "LIVE_CHANGE",
        "slow down: the project is over its update budget, retry shortly",
      );
    }
  }

  /** Compact now: snapshot the whole document and clear the update log. */
  async checkpoint(name: string): Promise<{ version: number }> {
    const entry = await this.entry(name);

    await entry.store.snapshot(
      entry.project.checkpoint(),
      entry.project.version,
      entry.project.exportAnswers(),
    );
    entry.project.noteCompacted();

    return { version: entry.project.version };
  }

  /**
   * Adopt one client update. The project validates it on the live document
   * and undoes refusals; persistence lands before the caller broadcasts,
   * so a restart can only lose what nobody was told about, and a fresh
   * state vector resends it.
   */
  apply(
    name: string,
    update: string,
    origin: TransactionOrigin = null,
    authorship?: { readonly since: string; readonly restores: boolean },
  ): Promise<{ project: LiveProject } & AppliedUpdate> {
    return this.serial(name, (entry) => entry.project.applyUpdate(update, origin, authorship));
  }

  /** An exact agent replacement against the current text. */
  async agentText(
    name: string,
    call: AgentTextCall,
  ): Promise<{
    project: LiveProject;
    version: number;
    text: string;
    update: string | null;
  }> {
    this.takeBudget(name, updateCost(call.file.length + call.old.length + call.next.length));

    return await this.serial(name, (entry) =>
      entry.project.agentText(call.key, call.file, call.old, call.next),
    );
  }

  /** An agent file creation. */
  async agentCreate(
    name: string,
    call: AgentCreateCall,
  ): Promise<{
    project: LiveProject;
    version: number;
    text: string;
    update: string | null;
  }> {
    this.takeBudget(name, updateCost(call.file.length + call.text.length));

    return await this.serial(name, (entry) =>
      entry.project.agentCreate(call.key, call.file, call.text),
    );
  }

  /** Agent canvas ops as one transaction. */
  async agentCanvas(
    name: string,
    call: AgentCanvasCall,
  ): Promise<{
    project: LiveProject;
    version: number;
    text: string;
    update: string | null;
  }> {
    this.takeBudget(name, updateCost(JSON.stringify(call.ops).length));

    return await this.serial(name, (entry) => entry.project.agentCanvas(call.key, call.ops));
  }

  /**
   * Seed an empty project with the starting content, exactly once. The
   * provisioning route calls this before minting the token, so every live
   * project opens with the sample. A second provision of a name changes
   * nothing: only a version-0 empty document seeds, and any adopted update
   * (including a wipe) moves the clock, so re-provisioning keeps every
   * edit and a wiped project stays empty.
   */
  provision(
    name: string,
    seed: string,
  ): Promise<
    { project: LiveProject } & { seeded: boolean; version: number; update: string | null }
  > {
    return this.serial(name, (entry) => {
      if (entry.project.version !== 0 || !entry.project.isEmpty()) {
        return { seeded: false, update: null, version: entry.project.version };
      }

      const adopted = entry.project.applyUpdate(seed, null);

      return { seeded: true, update: adopted.update, version: adopted.version };
    });
  }

  /**
   * One serialized turn per project: run the mutation, persist what it
   * adopted, and hand back what to broadcast. Memory adopts only what
   * storage kept: when storage throws, the project unloads and the next
   * turn reloads from what storage never lost. A null update means the
   * turn changed nothing and persists nothing.
   */
  private async serial<Result extends { update: string | null }>(
    name: string,
    run: (entry: PoolEntry) => Result,
  ): Promise<{ project: LiveProject } & Result> {
    const previous = this.turns.get(name) ?? Promise.resolve();

    const { promise: turn, resolve: release } = Promise.withResolvers<unknown>();

    this.turns.set(
      name,
      previous.then(() => turn),
    );
    await previous;

    try {
      const entry = await this.entry(name);

      // The hot path rechecks: a delete that landed after the entry was
      // cached refuses here, so no turn ever appends after the wipe. The
      // stale entry is dropped, so the next touch reloads and refuses.
      if (await this.buried(name)) {
        this.projects.delete(name);
        throw new LiveError("LIVE_GONE", "project deleted");
      }

      const result = run(entry);

      if (result.update !== null) {
        try {
          // The answer travels in the same put as its update: both exist or
          // neither does, so a crash can never report "applied" while the
          // change is lost.
          await entry.store.append(result.update, entry.project.takePendingAnswer());
        } catch (error) {
          this.projects.delete(name);
          throw error;
        }

        if (entry.store.shouldSnapshot() || entry.project.needsCompaction) {
          // Snapshots are idempotent full states: a crash between the
          // snapshot write and the log cleanup replays twice, harmlessly.
          // The checkpoint measures the document exactly where it encodes
          // anyway, and clears the compaction flag with a fresh baseline.
          await entry.store.snapshot(
            entry.project.checkpoint(),
            entry.project.version,
            entry.project.exportAnswers(),
          );
          entry.project.noteCompacted();
        }
      }

      return { project: entry.project, ...result };
    } finally {
      release(undefined);
    }
  }

  private entry(name: string): Promise<PoolEntry> {
    const ready = this.projects.get(name);

    if (ready !== undefined) {
      return Promise.resolve(ready);
    }

    const opening = this.opening.get(name);

    if (opening !== undefined) {
      return opening;
    }

    const load = (async () => {
      if (await this.buried(name)) {
        throw new LiveError("LIVE_GONE", "project deleted");
      }

      const store = this.stores(name);
      const stored = await store.load();

      // Recheck after the load: a delete that landed mid-load refuses
      // instead of caching and serving a wiped project.
      if (await this.buried(name)) {
        this.opening.delete(name);
        throw new LiveError("LIVE_GONE", "project deleted");
      }

      const project = new LiveProject();
      project.restore(stored.state, stored.clock, stored.log);
      project.restoreAnswers(stored.answers);

      const fresh = { project, store };
      this.projects.set(name, fresh);
      this.opening.delete(name);

      return fresh;
    })();

    this.opening.set(name, load);

    return load;
  }
}
