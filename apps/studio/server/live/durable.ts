import { Schema } from "effect";

import { MAX_IDEMPOTENT_ANSWERS, MAX_STORE_VALUE_CHARS, SNAPSHOT_EVERY } from "./limits.ts";
import type { ProjectStore, StoredAnswer, StoredDocument } from "./store.ts";

const StoredAnswerSchema = Schema.Struct({
  args: Schema.String,
  key: Schema.String,
  op: Schema.String,
  version: Schema.Number,
});

const LogValueSchema = Schema.Struct({
  answer: Schema.Union([StoredAnswerSchema, Schema.Null]),
  update: Schema.String,
});

const decodeLogValue = Schema.decodeUnknownSync(LogValueSchema);

const SnapshotMetaSchema = Schema.Struct({
  answers: Schema.optional(Schema.Array(StoredAnswerSchema)),
  chunks: Schema.Number,
  clock: Schema.Number,
});

const StoredSchema = Schema.Union([SnapshotMetaSchema, Schema.String]);

export type StoredValue = Schema.Schema.Type<typeof StoredSchema>;

const decodeStored = Schema.decodeUnknownSync(StoredSchema);
const decodeSnapshotMeta = Schema.decodeUnknownSync(SnapshotMetaSchema);
const decodeStoredText = Schema.decodeUnknownSync(Schema.String);

/**
 * One snapshot part holds at most this many characters. Runtimes cap a
 * single storage value (Cello holds SQLITE_LIMIT_LENGTH at 2,200,000
 * bytes): a whole-document snapshot of a large project would throw above
 * it, so the snapshot is one meta key plus this many part keys. Parts stay
 * far below the cap; the meta key decides how many to read back.
 */
const SNAPSHOT_CHUNK_BYTES = 1_000_000;

/** Every key one project's store touches carries its name: one store serves one project. */
const namespaced = (name: string, key: string): string => `live:${name}:${key}`;

const snapshotPart = (name: string, index: number): string =>
  namespaced(name, `ysnapshot:${index}`);

/**
 * The narrow slice of Durable Object storage the live document needs. Both
 * `ctx.storage` and tests implement this; the class below stays honest.
 * Every value is a coded update string or the snapshot meta: both JSON.
 * Keys from before the Yjs cutover are ignored, so an upgraded room starts
 * from an empty document rather than a half-remembered one.
 */
export interface KeyStore {
  readonly delete: (key: string) => Promise<void>;
  readonly get: (key: string) => Promise<StoredValue | null>;
  readonly list: (prefix: string) => Promise<string[]>;
  readonly put: (key: string, value: StoredValue) => Promise<void>;
}

/**
 * The shape `ctx.storage` has, without importing Cloudflare types. Values
 * are the document's own shapes: anything else fails decoding in keyStoreOf.
 */
export interface DurableStorage {
  readonly delete: (key: string) => Promise<boolean>;
  readonly get: (key: string) => Promise<StoredValue | undefined>;
  readonly list: (options: { prefix: string }) => Promise<Map<string, StoredValue>>;
  readonly put: (key: string, value: StoredValue) => Promise<void>;
}

/** Adapt a room's storage to the narrow slice the document needs. */
export const keyStoreOf = (storage: DurableStorage): KeyStore => ({
  delete: async (key) => {
    await storage.delete(key);
  },
  get: async (key) => {
    const raw = await storage.get(key);

    if (raw === undefined || raw === null) {
      return null;
    }

    return decodeStored(raw);
  },
  list: async (prefix) => {
    const keys = await storage.list({ prefix });

    return [...keys.keys()];
  },
  put: (key, value) => storage.put(key, value),
});

/**
 * Read the snapshot a meta key names, whole or chunked. A meta key without
 * its parts is corruption, and it throws loudly: falling back to an empty
 * document would silently drop the project.
 */
const snapshotOf = async (
  keys: KeyStore,
  name: string,
  meta: StoredValue | null,
): Promise<{
  answers: StoredAnswer[];
  clock: number;
  state: string | null;
}> => {
  if (meta === null) {
    return { answers: [], clock: 0, state: null };
  }

  let decoded: Schema.Schema.Type<typeof SnapshotMetaSchema>;

  try {
    decoded = decodeSnapshotMeta(meta);
  } catch {
    throw new Error("live snapshot meta does not parse");
  }

  const gets = await Promise.all(
    Array.from({ length: decoded.chunks }, (_, index) => keys.get(snapshotPart(name, index))),
  );

  const texts = gets.map((part, index) => {
    try {
      return decodeStoredText(part);
    } catch {
      throw new TypeError(`snapshot part ${index} of ${decoded.chunks} is missing`);
    }
  });

  return {
    answers: [...(decoded.answers ?? [])],
    clock: decoded.clock,
    state: texts.join(""),
  };
};

/**
 * One log value: the update with the answer it earned. Values written
 * before answers rode along read as a bare coded update, which restore
 * validates by applying; anything else throws loudly instead of stashing
 * an answer the room would then apply twice. Empty values predate even
 * that and carry nothing, so they stay skipped the way they always were.
 */
const decodeLogValueEntry = (
  value: StoredValue | null,
): { answer: StoredAnswer | null; update: string } | null => {
  const text = decodeStoredText(value);

  if (text === "") {
    return null;
  }

  try {
    const parsed: unknown = JSON.parse(text);

    return decodeLogValue(parsed);
  } catch {
    return { answer: null, update: text };
  }
};

/** Runtimes cap a single storage value near 2 MB: fail loudly past it. */
const checkValueSize = (value: string, what: string): void => {
  if (value.length > MAX_STORE_VALUE_CHARS) {
    throw new Error(
      `${what} holds ${value.length} characters, past the ${MAX_STORE_VALUE_CHARS} per-value limit`,
    );
  }
};

/**
 * Project storage on a Durable Object: one snapshot plus one key per
 * applied update since. Restarts replay the log over the snapshot, and
 * replaying an update twice is harmless, so a crash anywhere in the
 * snapshot rewrite still loads the whole document.
 */
export class DurableStore implements ProjectStore {
  private appends = 0;
  private readonly keys: KeyStore;
  private readonly name: string;

  /**
   * The store serves exactly one project: every key carries its name, so
   * two names sharing one storage cannot read or overwrite each other's
   * snapshot and log. Cross-project isolation no longer rests only on
   * one-DO-per-project routing.
   */
  constructor(keys: KeyStore, name: string) {
    this.keys = keys;
    this.name = name;
  }

  async load(): Promise<StoredDocument> {
    const {
      answers: metaAnswers,
      clock,
      state,
    } = await snapshotOf(
      this.keys,
      this.name,
      await this.keys.get(namespaced(this.name, "ysnapshot")),
    );

    const listed = await this.keys.list(namespaced(this.name, "ylog:"));
    const names = listed.toSorted();
    const values = await Promise.all(names.map((name) => this.keys.get(name)));

    const log: string[] = [];
    const seen = new Map<string, StoredAnswer>();

    for (const answer of metaAnswers) {
      seen.set(`${answer.op}:${answer.key}:${answer.args}`, answer);
    }

    for (const value of values) {
      const entry = decodeLogValueEntry(value);

      if (entry === null) {
        continue;
      }

      log.push(entry.update);

      if (entry.answer !== null) {
        const { answer } = entry;
        seen.set(`${answer.op}:${answer.key}:${answer.args}`, answer);
      }
    }

    this.appends = log.length;

    return {
      answers: [...seen.values()].slice(-MAX_IDEMPOTENT_ANSWERS),
      clock,
      log,
      state,
    };
  }

  /**
   * One put carries the update with the answer it earned: both exist or
   * neither does, and the value stays far below the per-value limit for
   * every update the room allows.
   */
  async append(update: string, answer: StoredAnswer | null = null): Promise<void> {
    // List-then-put stays within this project's own prefix: a shared
    // storage can no longer collide two names onto one log.
    const names = await this.keys.list(namespaced(this.name, "ylog:"));
    const value = JSON.stringify({ answer, update });
    checkValueSize(value, "the log value");
    await this.keys.put(namespaced(this.name, `ylog:${names.length}`), value);
    this.appends += 1;
  }

  shouldSnapshot(): boolean {
    return this.appends >= SNAPSHOT_EVERY;
  }

  async snapshot(state: string, clock: number, answers: readonly StoredAnswer[]): Promise<void> {
    // New snapshot first, meta second, stale keys last: a crash anywhere
    // in between still loads the whole document, because load replays
    // every log key and duplicate updates merge harmlessly. The compact
    // answers ride the same meta value as the chunk count and clock: one
    // value, so versions and files can never disagree about what applied.
    const total = Math.max(1, Math.ceil(state.length / SNAPSHOT_CHUNK_BYTES));

    await Promise.all(
      Array.from({ length: total }, (_, index) =>
        this.keys.put(
          snapshotPart(this.name, index),
          state.slice(index * SNAPSHOT_CHUNK_BYTES, (index + 1) * SNAPSHOT_CHUNK_BYTES),
        ),
      ),
    );

    const meta: StoredValue = {
      answers: answers.slice(-MAX_IDEMPOTENT_ANSWERS),
      chunks: total,
      clock,
    };

    checkValueSize(JSON.stringify(meta), "the snapshot meta");
    await this.keys.put(namespaced(this.name, "ysnapshot"), meta);

    const names = await this.keys.list(namespaced(this.name, "ylog:"));

    const chunkNames = await this.keys.list(namespaced(this.name, "ysnapshot:"));

    const staleChunks = chunkNames.filter((name) => {
      const index = Number(name.slice(namespaced(this.name, "ysnapshot:").length));

      return !Number.isInteger(index) || index < 0 || index >= total;
    });

    await Promise.all([
      ...names.map((name) => this.keys.delete(name)),
      ...staleChunks.map((name) => this.keys.delete(name)),
    ]);

    this.appends = 0;
  }
}

/**
 * Wipe one project's storage: every key its store touches. True when keys
 * existed, so deleting again after an interrupted deletion still finishes
 * the cleanup but a stranger naming an unknown project learns nothing
 * beyond the 404 the route already answers.
 */
export const destroyProjectStorage = async (keys: KeyStore, name: string): Promise<boolean> => {
  const found = await keys.list(`live:${name}:`);

  await Promise.all(found.map((key) => keys.delete(key)));

  return found.length > 0;
};

/**
 * A deleted project's marker: `live:tombstone:<name>`. Project ids are
 * lowercase letters and digits, so no wiped prefix ever matches it, and
 * it survives the wipe that follows. Ids are never reused, so a marker
 * never blocks a new project.
 */
const tombstoneOf = (name: string): string => `live:tombstone:${name}`;

/**
 * Delete a project finally: wipe its storage, then write the tombstone
 * that stays. From then on every connection of it is neither heard nor
 * told, `pool.apply`, agent calls, provision and new upgrades are
 * refused, and the in-memory project is dropped on the next touch.
 */
export const buryProject = async (keys: KeyStore, name: string): Promise<boolean> => {
  const destroyed = await destroyProjectStorage(keys, name);
  await keys.put(tombstoneOf(name), "1");

  return destroyed;
};

/** Whether the project's tombstone stands: deleted is deleted. */
export const isBuried = async (keys: KeyStore, name: string): Promise<boolean> =>
  (await keys.get(tombstoneOf(name))) !== null;
