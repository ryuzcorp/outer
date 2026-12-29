import {
  AGENT_ORIGIN,
  MAX_SHOT_CHARS,
  ARTBOARDS_KEY,
  CANVAS_MAP,
  CONNECTIONS_KEY,
  FILES_MAP,
  LiveError,
  MAX_ARTBOARDS,
  MAX_CONNECTIONS,
  MAX_COORD,
  applyTextEdits,
  artboardsForFiles,
  checkArtboard,
  checkId,
  checkName,
  checkPagePath,
  checkProjectPath,
  checkSetOp,
  decodeUpdate,
  diffToEdits,
  disconnect,
  docFingerprint,
  encodeDiff,
  encodeUpdate,
  exportStudioJson,
  importManifest,
  isCode,
  isEmptyDoc,
  mediaTypeOf,
  parseManifest,
  parseMedia,
  readFiles,
  readText,
  setArtboard,
  textOf,
  wholeValues,
} from "areia/live";
import type { CanvasOp, Manifest, Selection, TransactionOrigin } from "areia/live";
import { Schema } from "effect";
/**
 * One authoritative live document per project: a `Y.Doc` holding the files
 * and the canvas, a version counter for human-readable answers, and who
 * is looking. Pure state, no I/O: the pool persists what `applyUpdate`
 * and the agent calls return, before the room broadcasts them.
 *
 * Trust: nothing from a client is trusted. An update is decoded, then
 * applied to the live document under a one-shot watch. Only when the
 * mutated document passes every limit (file count, file size, project
 * size, the structural allowlist below) does the room keep it; otherwise
 * the mutation is undone and the caller hears the reason on the still-open
 * socket. A refused update is never logged, broadcast nor stored. Persons
 * are never judged on syntax: two valid edits can merge into broken code.
 */
import * as Y from "yjs";

import { beforeUpdate, leftOut } from "./conflicts.ts";
import type { Before } from "./conflicts.ts";
import {
  MAX_ENCODED_BYTES,
  MAX_FILES,
  MAX_FILE_SIZE,
  MAX_IDEMPOTENT_ANSWERS,
  MAX_MESSAGE_BYTES,
  MAX_PROJECT_SIZE,
  MAX_REPAIRED_ARTBOARDS,
  MAX_SHOT_DIMENSION,
  PRESENCE_TTL_MS,
} from "./limits.ts";
import type { StoredAnswer } from "./store.ts";

export interface Presence {
  /** Server-assigned: `editor-N` in arrival order, never claimed by a client. */
  readonly author: string;
  readonly selection: Selection;
  /** True when this connection renders the canvas and answers screenshots. */
  readonly shots: boolean;
  readonly at: number;
}

/** A screenshot answer the room may hand to an agent. */
export interface ShotAnswer {
  /** The connection that provided it: only the asked tab's answer counts. */
  readonly provider: string;
  readonly png: string | null;
  /** Artboards the picture could not show as they are now. */
  readonly missing: readonly string[];
}

/** The whole document at one version, for joins and MCP reads. */
export interface ProjectSnapshot {
  readonly version: number;
  readonly files: Record<string, string>;
  /** The canvas as `studio.json`. */
  readonly canvas: string;
}

/** One adopted update: what changed, the new version, and the coded update. */
export interface AppliedUpdate {
  readonly changed: readonly string[];
  readonly version: number;
  /** Null when the document already held all of it: nothing to keep or tell. */
  readonly update: string | null;
  /** Server-side conflict repair to broadcast after the client's update, if any. */
  readonly repair?: string | null;
  /** What to tell the author when their change could not be kept. */
  readonly note?: string;
}

interface Settled {
  /** What settling changed, for everyone who already has the update. */
  readonly repair: Uint8Array | null;
  /** What to tell the author when their change was left out. */
  readonly note?: string;
}

const NOTHING_SETTLED: Settled = { repair: null };

/** Several updates as one, or null when there is none. */
const joined = (...updates: readonly (Uint8Array | null)[]): Uint8Array | null => {
  const some = updates.filter((update) => update !== null);

  return some.length === 0 ? null : Y.mergeUpdates(some);
};

interface PendingShot {
  readonly provider: string;
  readonly resolve: (answer: ShotAnswer) => void;
  readonly timer: NodeJS.Timeout;
}

/**
 * Agent answers remembered by retry key, so a lost answer never applies
 * twice. Entries live under operation, key and argument fingerprint: two
 * callers sharing one attempt value but sending different edits get
 * independent answers instead of the first caller's result, and neither
 * ever applies twice.
 */
interface AgentAnswer {
  readonly version: number;
  readonly text: string;
  /** The coded update that applied, for the pool to persist; null for a replayed answer. */
  readonly update: string | null;
}

interface UpdateInspection {
  readonly foreign: string | null;
  readonly fileKeys: readonly string[];
}

/** A file to write beside `from` for an artboard that must not share it. */
interface FileCopy {
  readonly from: string;
  readonly text: string;
}

interface ArtboardSnapshot {
  readonly entries: Set<Y.Map<unknown>>;
  readonly ids: Set<string>;
}

/**
 * Inspect an incoming update's root touches without applying it: any unknown
 * root name (to refuse before it leaves an empty stub in `doc.share`) plus
 * any `files` map keys being created or replaced (so concurrent file adds
 * can preserve the prior text if LWW overwrites the map entry).
 */
const inspectUpdate = (update: Uint8Array): UpdateInspection => {
  let structs: readonly (Y.GC | Y.Item | Y.Skip)[];

  try {
    ({ structs } = Y.decodeUpdate(update));
  } catch {
    return { fileKeys: [], foreign: null };
  }

  const fileKeys: string[] = [];

  for (const struct of structs) {
    if (!(struct instanceof Y.Item)) {
      continue;
    }

    const { parent, parentSub } = struct;

    // A struct reference (ID) is a nested type, never a root: anything
    // else the decoder hands back is a root name. An exotic non-string
    // still refuses fail-closed, stringified into the reason.
    if (parent !== null && !(parent instanceof Y.ID)) {
      const root = String(parent);

      if (root !== FILES_MAP && root !== CANVAS_MAP) {
        return { fileKeys: [], foreign: `unknown document root ${root}` };
      }

      if (root === FILES_MAP && parentSub !== null) {
        fileKeys.push(parentSub);
      }
    }
  }

  return { fileKeys, foreign: null };
};

/**
 * The text of each file `update` creates, as its author wrote it, even where it
 * lost its path to a file already there. `prior` is the document before the
 * update; the copy it is applied to here keeps what was removed.
 */
const newFileTexts = (prior: Uint8Array, update: Uint8Array): ReadonlyMap<string, string> => {
  const { ds, structs } = Y.decodeUpdate(update);
  const scratch = new Y.Doc({ gc: false });
  Y.applyUpdate(scratch, prior);
  Y.applyUpdate(scratch, update);
  const texts = new Map<string, string>();

  for (const struct of structs) {
    if (
      !(struct instanceof Y.Item) ||
      struct.parent instanceof Y.ID ||
      String(struct.parent) !== FILES_MAP ||
      struct.parentSub === null
    ) {
      continue;
    }

    const { client, clock } = struct.id;
    const held = scratch.store.clients.get(client);
    const file = held?.[Y.findIndexSS(held, clock)];

    if (!(file instanceof Y.Item && file.content instanceof Y.ContentType)) {
      continue;
    }

    let text = "";

    for (let item = file.content.type._start; item !== null; item = item.right) {
      if (item.content instanceof Y.ContentString) {
        // What the author typed and removed again is not part of the file.
        for (let at = 0; at < item.length; at += 1) {
          if (!Y.isDeleted(ds, Y.createID(item.id.client, item.id.clock + at))) {
            text += item.content.str.charAt(at);
          }
        }
      }
    }

    texts.set(struct.parentSub, text);
  }

  return texts;
};

/** The exact canvas fields a manifest artboard holds. */
const ARTBOARD_FIELDS = {
  duration: true,
  file: true,
  height: true,
  id: true,
  name: true,
  path: true,
  width: true,
  x: true,
  y: true,
} as const;

/** The exact canvas fields a manifest connection holds. */
const CONNECTION_FIELDS = {
  from: true,
  id: true,
  to: true,
  transition: true,
} as const;

const decodeStringField = Schema.decodeUnknownSync(Schema.String);
const decodeNumberField = Schema.decodeUnknownSync(Schema.Number);

const StoredAnswerSchema = Schema.Struct({
  args: Schema.String,
  key: Schema.String,
  op: Schema.String,
  version: Schema.Number,
});

/** A decoded string field, or null when the value is not a plain string. */
const stringField = (entry: Y.Map<unknown>, key: string): string | null => {
  try {
    return decodeStringField(entry.get(key));
  } catch {
    return null;
  }
};

/** A decoded finite number field, or null when the value is not one. */
const numberField = (entry: Y.Map<unknown>, key: string): number | null => {
  try {
    const count = decodeNumberField(entry.get(key));

    return Number.isFinite(count) ? count : null;
  } catch {
    return null;
  }
};

/** A decoded non-empty op string, or null for anything else at runtime. */
const opString = (value: string): string | null => {
  try {
    const text = decodeStringField(value);

    return text === "" ? null : text;
  } catch {
    return null;
  }
};

/** A decoded finite op number, or null for anything else at runtime. */
const opNumber = (value: number): number | null => {
  try {
    const count = decodeNumberField(value);

    return Number.isFinite(count) ? count : null;
  } catch {
    return null;
  }
};

/** True for exactly the shared type: subclasses like XmlText fail. */
const isPlainText = (value: unknown): value is Y.Text =>
  value instanceof Y.Text && value.constructor === Y.Text;

/** True for exactly the shared type: no other root kind travels here. */
const isPlainMap = (value: unknown): value is Y.Map<unknown> =>
  value instanceof Y.Map && value.constructor === Y.Map;

/** True for exactly the shared type: no other list kind travels here. */
const isPlainArray = (value: unknown): value is Y.Array<unknown> =>
  value instanceof Y.Array && value.constructor === Y.Array;

/**
 * Attributes yjs stores on the type itself, outside its content: set via
 * `setAttribute`, invisible to `toDelta` and length, but encoded, synced
 * and snapshotted. Tombstoned attributes do not count: undo marks refused
 * attributes deleted instead of removing them, and a later honest edit
 * must not trip over that residue. The storage is public in the pinned
 * yjs 13.x declarations.
 */
const liveAttributes = (type: Y.Text | Y.Array<unknown>): number => {
  let live = 0;

  for (const item of type._map.values()) {
    if (item.deleted !== true) {
      live += 1;
    }
  }

  return live;
};

/**
 * An unknown root left behind by an undone refusal, or never filled: every
 * map entry tombstoned, every list and text node tombstoned. Structural,
 * never by class: remote-created roots do not share the local
 * constructors, so the check reads liveness flags, not the type. Anything
 * live is a hiding place and refuses; tombstones are residue the room
 * counts toward the encoded bound instead of tripping over.
 */
/** One root type from the document's share, whatever the update created. */
type ShareRoot = Y.Doc["share"] extends Map<string, infer Root> ? Root : never;

const isEmptyResidue = (value: ShareRoot): boolean => {
  for (const item of value._map.values()) {
    if (item.deleted !== true) {
      return false;
    }
  }

  let node = value._start;

  while (node !== null) {
    if (node.deleted !== true) {
      return false;
    }

    node = node.right;
  }

  return true;
};

/**
 * A short fingerprint distinguishing one call's arguments from another's:
 * arithmetic djb2, so different argument lists land in different entries.
 */
const fingerprintArgs = (parts: readonly string[]): string => {
  let hash = 5381;

  for (const part of parts) {
    hash = (hash * 33 + part.length) % 4_294_967_296;

    for (let i = 0; i < part.length; i += 1) {
      hash = (hash * 33 + (part.codePointAt(i) ?? 0)) % 4_294_967_296;
    }
  }

  return hash.toString(36);
};

/**
 * What one mutation touched: paths whose file entry changed, and whether
 * anything outside the files map (the canvas) changed with it.
 */
interface Observed {
  /** Whether the document took anything from it. */
  readonly landed: boolean;
  readonly changedPaths: Set<string>;
  readonly canvasTouched: boolean;
}

/**
 * One authoritative live document: the files, the canvas, and who watches.
 * The pool serializes callers per project, so apply-then-check needs no
 * lock of its own.
 */
export class LiveProject {
  private doc = new Y.Doc();
  /** Applied updates so far: human-readable versions, not ordering. */
  private clock = 0;
  private readonly answers = new Map<
    string,
    { args: string; key: string; op: string; version: number }
  >();
  /** The answer the next store append must carry beside its update. */
  private pendingAnswer: StoredAnswer | null = null;
  private readonly presence = new Map<string, Presence>();
  private readonly shots = new Map<string, PendingShot>();
  /**
   * The running screenshot round trip, when one is: concurrent callers
   * share it instead of sending another `shot.request` to the provider.
   */
  private shotFlight: Promise<ShotAnswer> | null = null;
  /** Byte length per file, so limits need no full walk per update. */
  private readonly sizes = new Map<string, number>();
  private totalBytes = 0;
  /**
   * The whole coded document's size: exact wherever it is encoded anyway
   * (snapshots, checkpoints), estimated between them by adding update
   * sizes. Only ever gates an exact measure, never a refusal by itself.
   */
  private encodedBytes = 0;
  /** The exact size at the last snapshot: the baseline growth is judged on. */
  private snapshotExact = 0;
  /** True while the coded document is past its bound: the pool snapshots. */
  private compactRequested = false;
  /**
   * Reverts the current mutation when validation refuses it. The stack is
   * cleared after every mutation, so it never holds more than one item and
   * undo reverts exactly the update under check. Agent transactions carry
   * the agent origin, so it is tracked beside the default null origin from
   * the start; browser updates arrive with a null origin and need no branch.
   */
  private rebounder = new Y.UndoManager(this.doc, {
    trackedOrigins: new Set([null, AGENT_ORIGIN]),
  });

  get version(): number {
    return this.clock;
  }

  /**
   * True when the document holds no files and no canvas: nothing was ever
   * adopted, so provisioning may seed. A wiped project still carries its
   * version, so the provision guard pairs this with version 0.
   */
  isEmpty(): boolean {
    return isEmptyDoc(this.doc);
  }

  /** The whole coded document, for snapshots and joins. */
  checkpoint(): string {
    const bytes = Y.encodeStateAsUpdate(this.doc);
    // The document is encoded anyway: record its exact size for the bound.
    this.encodedBytes = bytes.length;

    return encodeUpdate(bytes);
  }

  /** True while the coded document is past its bound: the pool snapshots. */
  get needsCompaction(): boolean {
    return this.compactRequested;
  }

  /** The pool snapshotted: the estimate is exact again, growth re-baselined. */
  noteCompacted(): void {
    this.compactRequested = false;
    this.snapshotExact = this.encodedBytes;
  }

  /** This document's state vector, for the sync handshake. */
  stateVector(): string {
    return encodeUpdate(Y.encodeStateVector(this.doc));
  }

  /** What a peer holding `vector` still misses. */
  diffSince(vector: Uint8Array): string {
    return encodeDiff(this.doc, vector);
  }

  /** Files plus the canvas export: equality for tests. */
  fingerprint(): string {
    return docFingerprint(this.doc);
  }

  snapshot(): ProjectSnapshot {
    return {
      canvas: exportStudioJson(this.doc),
      files: readFiles(this.doc),
      version: this.clock,
    };
  }

  file(path: string): string | null {
    return readText(this.doc, path);
  }

  manifest(): Manifest {
    return parseManifest(exportStudioJson(this.doc));
  }

  /** Rebuild from storage: the snapshot, then every logged update. */
  restore(state: string | null, clock: number, log: readonly string[]): void {
    this.doc = new Y.Doc();
    this.answers.clear();
    this.pendingAnswer = null;
    this.rebounder = new Y.UndoManager(this.doc, {
      trackedOrigins: new Set([null, AGENT_ORIGIN]),
    });

    if (state !== null) {
      Y.applyUpdate(this.doc, decodeUpdate(state));
    }

    for (const code of log) {
      Y.applyUpdate(this.doc, decodeUpdate(code));
    }

    this.clock = clock + log.length;
    this.rebuildSizes();
    // The base64 estimate is close enough to gate exact measures only.
    this.encodedBytes = Math.ceil(
      ((state?.length ?? 0) + log.reduce((sum, code) => sum + code.length, 0)) * 0.75,
    );
    this.snapshotExact = this.encodedBytes;
    this.compactRequested = false;
    // The load is not a mutation to revert: a later refusal must undo only
    // its own update, never the restored document.
    this.rebounder.clear();
  }

  /**
   * Adopt one client update: apply it, then check limits and structure on
   * the live document, undoing on refusal. A refused update costs the apply
   * plus its inverse, never a full copy: encoding a 5 MB document per
   * keystroke would burn the room's whole thread. Malformed, foreign or
   * oversize updates throw and leave the document untouched.
   */
  applyUpdate(
    code: string,
    origin: TransactionOrigin = null,
    authorship?: { readonly since: string; readonly restores: boolean },
  ): AppliedUpdate {
    let update: Uint8Array;

    try {
      update = decodeUpdate(code);
    } catch {
      throw new LiveError("LIVE_CHANGE", "the update is not base64");
    }

    if (update.length > MAX_MESSAGE_BYTES) {
      throw new LiveError("LIVE_CHANGE", "the update is over the size bound");
    }

    // Updates that name a root the document must never hold are refused
    // before they touch the live document: undo empties what a refused
    // update created but cannot remove its root type from the share, so
    // refusing after the apply would leave one empty stub per hostile
    // root forever. Decoding names costs ~0.01 ms at 1 KB and ~0.1 ms at
    // 500 KB — noise beside the apply itself. The `checkRoots` backstop
    // below still refuses anything this misses.
    const { fileKeys, foreign } = inspectUpdate(update);

    if (foreign !== null) {
      throw new LiveError("LIVE_CHANGE", foreign);
    }

    // Past the bound every update pays one exact measure before it runs, so
    // growth is judged on numbers, never on the estimate.
    const preExact = this.encodedBytes > MAX_ENCODED_BYTES ? this.measureEncoded() : null;
    const beforeArtboards = this.artboardEntries();
    const { beforeFiles, prior } = this.standing(fileKeys);

    const before = authorship && this.concurrency(update, authorship);
    let observed;

    try {
      observed = this.observe(() => {
        Y.applyUpdate(this.doc, update, origin);
      });
    } catch {
      this.rebounder.undo();
      this.rebounder.clear();
      throw new LiveError("LIVE_CHANGE", "the update does not apply to this document");
    }

    // A tab's diff names every deletion the document ever saw, so most
    // resends hold nothing new: no version, no log entry, no broadcast. One
    // that waits for updates it depends on is news, and must be kept.
    const { pendingDs, pendingStructs } = this.doc.store;

    if (!observed.landed && pendingDs === null && pendingStructs === null) {
      return { changed: [], update: null, version: this.clock };
    }

    const boards = observed.canvasTouched
      ? this.repairDuplicateArtboards(
          update,
          beforeArtboards.entries,
          beforeArtboards.ids,
          beforeFiles,
          observed.changedPaths,
          prior,
        )
      : null;

    const merged = before ? this.settleWriters(before, observed.changedPaths) : NOTHING_SETTLED;
    const repairBytes = joined(boards, merged.repair);

    // Browser updates are never judged on syntax: two valid edits can
    // merge into broken code, and resending the same update after every
    // reconnect must not lock the person out. Only structure and limits.
    // Validation itself never leaks a mutation: an unexpected throw refuses
    // like any other problem, after the undo below.
    const changed = [...observed.changedPaths];

    let problem: string | null;

    try {
      problem = this.validateObserved(
        changed,
        observed.canvasTouched,
        update.length + (repairBytes?.length ?? 0),
        preExact,
      );
    } catch {
      problem = "the update was rejected";
    }

    if (problem !== null) {
      // The undone mutation still leaves tombstones behind: count the whole
      // refused update toward the estimate, so residue cannot hide past the
      // encoded bound. The next exact measure corrects any overcount. The
      // undone root types stay in the share as empty stubs (undo cannot
      // remove them); the root check below lets empty stubs pass, so the
      // leftover keys never lock the project.
      this.encodedBytes += update.length;
      this.rebounder.undo();
      this.rebounder.clear();
      throw new LiveError("LIVE_CHANGE", problem);
    }

    this.commitSizes(changed);
    this.rebounder.clear();
    this.clock += 1;

    if (repairBytes !== null) {
      return {
        changed,
        note: merged.note,
        repair: encodeUpdate(repairBytes),
        update: encodeUpdate(Y.mergeUpdates([update, repairBytes])),
        version: this.clock,
      };
    }

    return { changed, update: code, version: this.clock };
  }

  /**
   * The files an update would set anew where one stands, as they are, and the
   * document to read the newcomers' own text from if one of them has to move.
   */
  private standing(keys: readonly string[]) {
    const beforeFiles = new Map<string, string>();

    for (const key of keys) {
      const have = readText(this.doc, key);

      if (have !== null) {
        beforeFiles.set(key, have);
      }
    }

    return { beforeFiles, prior: beforeFiles.size > 0 ? Y.encodeStateAsUpdate(this.doc) : null };
  }

  /** Set up to settle an update whose author had not seen everything it touches. */
  private concurrency(
    update: Uint8Array,
    { restores, since }: { readonly since: string; readonly restores: boolean },
  ): Before | null {
    try {
      const seen = Y.decodeStateVector(decodeUpdate(since));

      return beforeUpdate(this.doc, update, { restores, since: seen });
    } catch {
      // Garbage: applying the update is what refuses it.
      return null;
    }
  }

  /** Take the arriving update back when two writers' changes cannot both stand. */
  private settleWriters(before: Before, changed: ReadonlySet<string>): Settled {
    const files = this.filesMap();

    const texts = [...changed].flatMap((path) => {
      const text = files.get(path);

      return isCode(path) && text instanceof Y.Text ? [text] : [];
    });

    if (!leftOut(texts, before)) {
      return NOTHING_SETTLED;
    }

    const applied = Y.encodeStateVector(this.doc);

    while (this.rebounder.canUndo()) {
      this.rebounder.undo();
    }

    return {
      note: "Someone changed this at the same moment, so your change was left out.",
      repair: Y.encodeStateAsUpdate(this.doc, applied),
    };
  }

  /** The file each colliding artboard needs of its own, with its author's text. */
  private fileCopies(
    colliding: readonly Y.Map<unknown>[],
    shared: ReadonlySet<string>,
    written: ReadonlyMap<string, string>,
  ): ReadonlyMap<Y.Map<unknown>, FileCopy> {
    return new Map(
      colliding.flatMap((entry) => {
        const from = stringField(entry, "file");

        return from !== null && shared.has(from)
          ? [[entry, { from, text: written.get(from) ?? readText(this.doc, from) ?? "" }] as const]
          : [];
      }),
    );
  }

  /** Whether the copies fit every limit, so none is written past one. */
  private roomForCopies(
    copies: ReadonlyMap<Y.Map<unknown>, FileCopy>,
    replacedFiles: ReadonlyMap<string, string>,
    changedPaths: ReadonlySet<string>,
    updateBytes: number,
  ): boolean {
    const added = [...copies.values()].map(({ text }) => text.length);
    const bytes = added.reduce((sum, length) => sum + length, 0);
    // A file the newcomer wrote over goes back to what it held.
    const restored = new Set([...copies.values()].map(({ from }) => from));

    const total = this.totalWith(
      [...changedPaths].filter((path) => !restored.has(path) || !replacedFiles.has(path)),
    );

    return (
      added.every((length) => length <= MAX_FILE_SIZE) &&
      this.filesMap().size + copies.size <= MAX_FILES &&
      total + bytes <= MAX_PROJECT_SIZE &&
      this.encodedBytes + updateBytes + bytes <= MAX_ENCODED_BYTES
    );
  }

  /** Current artboard map entries and their ids before an update lands. */
  private artboardEntries(): ArtboardSnapshot {
    const entries = new Set<Y.Map<unknown>>();
    const ids = new Set<string>();
    const canvas = this.doc.share.get(CANVAS_MAP);
    const list = canvas instanceof Y.Map ? canvas.get(ARTBOARDS_KEY) : undefined;

    if (list instanceof Y.Array) {
      for (const entry of list) {
        if (entry instanceof Y.Map) {
          entries.add(entry);
          const id = stringField(entry, "id");

          if (id !== null) {
            ids.add(id);
          }
        }
      }
    }

    return { entries, ids };
  }

  /**
   * When two tabs add an artboard of the same kind concurrently, both land in
   * `canvas.artboards` with the same `id` and `file`. Give the newly arrived
   * duplicate a free id, file, path and spot instead of refusing it.
   */
  private repairDuplicateArtboards(
    update: Uint8Array,
    beforeEntries: ReadonlySet<Y.Map<unknown>>,
    beforeIds: ReadonlySet<string>,
    replacedFiles: ReadonlyMap<string, string>,
    changedPaths: Set<string>,
    prior: Uint8Array | null,
  ): Uint8Array | null {
    if (beforeIds.size === 0) {
      return null;
    }

    const canvas = this.doc.getMap(CANVAS_MAP);
    const raw = canvas.get(ARTBOARDS_KEY);

    if (!isPlainArray(raw)) {
      return null;
    }

    const all: Y.Map<unknown>[] = [];

    for (const entry of raw) {
      if (!isPlainMap(entry)) {
        return null;
      }

      all.push(entry);
    }

    // Only a newcomer beside the artboard that holds its id is renamed: what
    // stood before is never touched.
    const taken = new Set(
      all.flatMap((entry) => (beforeEntries.has(entry) ? [stringField(entry, "id")] : [])),
    );

    const colliding = all.filter(
      (entry) => !beforeEntries.has(entry) && taken.has(stringField(entry, "id")),
    );

    if (colliding.length === 0 || colliding.length > MAX_REPAIRED_ARTBOARDS) {
      return null;
    }

    const usedIds = new Set<string>(beforeIds);
    const usedNames = new Set<string>();
    const usedPaths = new Set<string>();
    const beforeFiles = new Set<string>();
    const usedFiles = new Set<string>(this.filesMap().keys());
    let maxRight = 0;

    for (const entry of all) {
      const id = stringField(entry, "id");
      const name = stringField(entry, "name");
      const path = entry.has("path") ? stringField(entry, "path") : null;
      const x = numberField(entry, "x") ?? 0;
      const width = numberField(entry, "width") ?? 0;

      if (id !== null) {
        usedIds.add(id);
      }

      if (beforeEntries.has(entry)) {
        if (name !== null) {
          usedNames.add(name);
        }

        if (path !== null) {
          usedPaths.add(path);
        }

        const file = stringField(entry, "file");

        if (file !== null) {
          beforeFiles.add(file);
        }
      }

      maxRight = Math.max(maxRight, x + width);
    }

    const copies = this.fileCopies(
      colliding,
      beforeFiles,
      prior === null ? new Map() : newFileTexts(prior, update),
    );

    if (!this.roomForCopies(copies, replacedFiles, changedPaths, update.length)) {
      return null;
    }

    const afterClient = Y.encodeStateVector(this.doc);

    const freeSlug = (base: string): string => {
      let count = 2;

      while (usedIds.has(`${base}-${count}`)) {
        count += 1;
      }

      const slug = `${base}-${count}`;
      usedIds.add(slug);

      return slug;
    };

    const freeName = (base: string): string => {
      if (!usedNames.has(base)) {
        usedNames.add(base);

        return base;
      }

      let count = 2;

      while (usedNames.has(`${base} ${count}`)) {
        count += 1;
      }

      const next = `${base} ${count}`;
      usedNames.add(next);

      return next;
    };

    const freeFile = (folder: string, slug: string): string => {
      let candidate = `${folder}${slug}.tsx`;
      let count = 2;

      while (usedFiles.has(candidate)) {
        candidate = `${folder}${slug}-${count}.tsx`;
        count += 1;
      }

      usedFiles.add(candidate);

      return candidate;
    };

    this.doc.transact(() => {
      for (const entry of colliding) {
        const oldId = stringField(entry, "id") ?? "artboard";
        const oldName = stringField(entry, "name") ?? oldId;
        const oldPath = entry.has("path") ? stringField(entry, "path") : null;
        const newId = freeSlug(oldId);
        const newName = freeName(oldName);

        entry.set("id", newId);
        entry.set("name", newName);

        if (oldPath !== null && usedPaths.has(oldPath)) {
          const newPath = `/${newId}`;
          entry.set("path", newPath);
          usedPaths.add(newPath);
        }

        const copy = copies.get(entry);

        if (copy !== undefined) {
          const slash = copy.from.lastIndexOf("/");
          const folder = slash === -1 ? "" : copy.from.slice(0, slash + 1);
          const newFile = freeFile(folder, newId);
          const replaced = replacedFiles.get(copy.from);

          if (replaced !== undefined) {
            const existing = textOf(this.doc, copy.from);
            existing.delete(0, existing.length);
            existing.insert(0, replaced);
            changedPaths.add(copy.from);
          }

          textOf(this.doc, newFile).insert(0, copy.text);
          changedPaths.add(newFile);
          entry.set("file", newFile);
        }

        const x = numberField(entry, "x");
        const y = numberField(entry, "y");
        const width = numberField(entry, "width") ?? 1080;

        if (
          x !== null &&
          y !== null &&
          all.some(
            (other) =>
              other !== entry && numberField(other, "x") === x && numberField(other, "y") === y,
          )
        ) {
          const nextX = maxRight + 80;
          entry.set("x", nextX);
          maxRight = nextX + width;
        }
      }
    }, null);

    return Y.encodeStateAsUpdate(this.doc, afterClient);
  }

  /**
   * An exact old/new replacement against the CURRENT text: no base, no
   * history. A mismatch throws with no change; unparseable results throw
   * and the project stays as it was. `key` is the caller's retry key: a
   * repeat of the same call answers from memory instead of applying twice.
   */
  agentText(key: string, file: string, old: string, next: string): AgentAnswer {
    const args = fingerprintArgs([file, old, next]);
    const known = this.recall("text", key, args);

    if (known !== undefined) {
      return {
        text: `already applied as update ${known}`,
        update: null,
        version: known,
      };
    }

    const answer = this.applyAgentText(file, old, next);
    this.remember("text", key, args, answer.version);
    this.noteAgent(artboardsForFiles(this.manifest(), [file])[0] ?? null);

    return answer;
  }

  /** A new file with its full text; an existing path throws. */
  agentCreate(key: string, file: string, text: string): AgentAnswer {
    const args = fingerprintArgs([file, text]);
    const known = this.recall("create", key, args);

    if (known !== undefined) {
      return {
        text: `already applied as update ${known}`,
        update: null,
        version: known,
      };
    }

    if (readText(this.doc, file) !== null) {
      // The room action reads `cause` to answer the closest current
      // text; anything else a write refuses stays a plain invalid.
      throw new LiveError("LIVE_CHANGE", `${file} already exists`, { cause: "exists" });
    }

    const problem = LiveProject.checkAgent(file, text, readFiles(this.doc));

    if (problem !== null) {
      throw new LiveError("LIVE_CHANGE", problem);
    }

    const update = this.transact(AGENT_ORIGIN, () => {
      textOf(this.doc, file).insert(0, text);
    });

    this.noteAgent(artboardsForFiles(this.manifest(), [file])[0] ?? null);

    const answer: AgentAnswer = {
      text: `created ${file} at update ${this.clock}`,
      update,
      version: this.clock,
    };

    this.remember("create", key, args, answer.version);

    return answer;
  }

  /** Canvas ops as one agent transaction over the canvas maps. */
  agentCanvas(key: string, ops: readonly CanvasOp[]): AgentAnswer {
    const args = fingerprintArgs([JSON.stringify(ops)]);
    const known = this.recall("canvas", key, args);

    if (known !== undefined) {
      return {
        text: `already applied as update ${known}`,
        update: null,
        version: known,
      };
    }

    const update = this.transact(AGENT_ORIGIN, () => {
      const problem = LiveProject.applyCanvasOps(this.doc, ops);

      if (problem !== null) {
        throw new LiveError("LIVE_CHANGE", problem);
      }
    });

    const answer: AgentAnswer = {
      text: `the canvas now holds ${this.manifest().artboards.length} artboard(s) at update ${this.clock}`,
      update,
      version: this.clock,
    };

    this.remember("canvas", key, args, answer.version);
    this.noteAgent(ops[0]?.id ?? null);

    return answer;
  }

  listPresence(): { connection: string; presence: Presence }[] {
    this.sweepPresence();
    const now = Date.now();
    const live: { connection: string; presence: Presence }[] = [];

    for (const [connection, presence] of this.presence) {
      if (now - presence.at < PRESENCE_TTL_MS) {
        live.push({ connection, presence });
      }
    }

    if (this.agentSeen !== null && now - this.agentSeen.at < PRESENCE_TTL_MS) {
      live.push({
        connection: "agent",
        presence: {
          at: this.agentSeen.at,
          author: "agent",
          selection: { artboard: this.agentSeen.artboard },
          shots: false,
        },
      });
    }

    return live;
  }

  /**
   * Presence authorship is never a client claim: the caller passes the
   * display name the room proved for this session, and the room stamps it.
   */
  setPresence(connection: string, author: string, presence: Omit<Presence, "author">): void {
    this.sweepPresence();
    this.presence.set(connection, { ...presence, author });
  }

  dropPresence(connection: string): Presence | null {
    const had = this.presence.get(connection) ?? null;
    this.presence.delete(connection);

    return had;
  }

  /** The artboard the agent last touched, while it edits. */
  private agentSeen: { artboard: string; at: number } | null = null;

  /** Remember the agent's current artboard; null boards leave no trace. */
  private noteAgent(artboard: string | null | undefined): void {
    if (artboard !== null && artboard !== undefined) {
      this.agentSeen = { artboard, at: Date.now() };
    }
  }

  /** Forget entries no heartbeat refreshed: maps must not grow on dead sockets. */
  private sweepPresence(): void {
    const now = Date.now();

    for (const [connection, presence] of this.presence) {
      if (now - presence.at >= PRESENCE_TTL_MS) {
        this.presence.delete(connection);
      }
    }
  }

  shotProviders(): string[] {
    const now = Date.now();
    const providers: string[] = [];

    for (const [connection, presence] of this.presence) {
      if (presence.shots && now - presence.at < PRESENCE_TTL_MS) {
        providers.push(connection);
      }
    }

    return providers;
  }

  /**
   * Ask an open editor tab for a screenshot. Answers who provided it, or
   * null pixels when no tab provides shots, nobody answers in time, or the
   * provider's answer is not a real PNG. Calls that arrive while one shot
   * is already running share its answer: one provider round trip no matter
   * how many callers pile on, so a screenshot burst cannot burn a victim
   * tab with a PNG encode per caller.
   */
  requestShot(
    send: (connection: string, message: { type: "shot.request"; id: string }) => void,
    timeoutMs: number,
  ): Promise<ShotAnswer> {
    const flight = this.shotFlight;

    if (flight !== null) {
      return flight;
    }

    const [provider] = this.shotProviders();

    if (provider === undefined) {
      return Promise.resolve({ missing: [], png: null, provider: "" });
    }

    const id = `${Date.now().toString(36)}${Math.floor(Math.random() * 1e6).toString(36)}`;
    const { promise, resolve } = Promise.withResolvers<ShotAnswer>();

    const timer = setTimeout(() => {
      this.shots.delete(id);
      resolve({ missing: [], png: null, provider });
    }, timeoutMs);

    this.shots.set(id, {
      provider,
      resolve: (answer) => {
        clearTimeout(timer);
        this.shots.delete(id);
        resolve(answer);
      },
      timer,
    });
    send(provider, { type: "shot.request", id });

    // The flight clears whichever way the shot ends, so the next call
    // starts a fresh round trip; a late answer lands on a deleted id and
    // is ignored by `resolveShot`.
    const shared: Promise<ShotAnswer> = promise.finally(() => {
      if (this.shotFlight === shared) {
        this.shotFlight = null;
      }
    });

    this.shotFlight = shared;

    return shared;
  }

  /**
   * Accept one screenshot answer: only from the connection the room asked,
   * only once, and only a real PNG within size and dimension bounds. A
   * forged answer from another tab is ignored, and a corrupt one answers
   * nothing instead of feeding the agent pixels from nowhere.
   */
  resolveShot(
    id: string,
    png: string | null,
    from: string,
    missing: readonly string[] = [],
  ): boolean {
    const pending = this.shots.get(id);

    if (pending === undefined || pending.provider !== from) {
      return false;
    }

    pending.resolve({
      missing,
      png: png === null ? null : LiveProject.checkPng(png),
      provider: pending.provider,
    });

    return true;
  }

  /**
   * A base64 PNG (bare, or after a `data:image/png;base64,` prefix) within
   * the size and dimension bounds, or null when it is not a real PNG.
   */
  private static checkPng(png: string): string | null {
    const bare = png.startsWith("data:image/png;base64,")
      ? png.slice("data:image/png;base64,".length)
      : png;

    if (bare.length === 0 || bare.length > MAX_SHOT_CHARS) {
      return null;
    }

    const bytes = LiveProject.decodeBytes(bare);

    if (bytes === null || !LiveProject.isBoundedPng(bytes)) {
      return null;
    }

    return bare;
  }

  /** Base64 to bytes, or null when it does not decode. */
  private static decodeBytes(bare: string): Uint8Array | null {
    try {
      const text = atob(bare);
      const bytes = new Uint8Array(text.length);

      for (const [index, char] of [...text].entries()) {
        bytes[index] = (char.codePointAt(0) ?? 0) % 256;
      }

      return bytes;
    } catch {
      return null;
    }
  }

  /**
   * True for a real PNG within the dimension bounds: signature plus the
   * IHDR chunk with length (8-11), type (12-15), width (16-19) and
   * height (20-23).
   */
  private static isBoundedPng(bytes: Uint8Array): boolean {
    // Offset and want, in order: the 8-byte signature, then the IHDR type.
    const magic = [
      [0, 137],
      [1, 80],
      [2, 78],
      [3, 71],
      [4, 13],
      [5, 10],
      [6, 26],
      [7, 10],
      [12, 73],
      [13, 72],
      [14, 68],
      [15, 82],
    ] as const;

    if (bytes.length < 29) {
      return false;
    }

    for (const [at, want] of magic) {
      if (bytes[at] !== want) {
        return false;
      }
    }

    const width = LiveProject.uint32(bytes, 16);
    const height = LiveProject.uint32(bytes, 20);

    return width >= 1 && height >= 1 && width <= MAX_SHOT_DIMENSION && height <= MAX_SHOT_DIMENSION;
  }

  /** Four big-endian bytes as an unsigned 32-bit number. */
  private static uint32(bytes: Uint8Array, at: number): number {
    return (
      (bytes[at] ?? 0) * 16_777_216 +
      (bytes[at + 1] ?? 0) * 65_536 +
      (bytes[at + 2] ?? 0) * 256 +
      (bytes[at + 3] ?? 0)
    );
  }

  private applyAgentText(file: string, old: string, next: string): AgentAnswer {
    const current = readText(this.doc, file);

    if (current === null) {
      throw new LiveError(
        "LIVE_CHANGE",
        `${file} does not exist. Pass create with its full text to add it.`,
      );
    }

    const at = old === "" ? current.length : current.indexOf(old);

    if (at === -1) {
      // The room action reads `cause` to answer the closest current
      // text; anything else an edit refuses stays a plain invalid.
      throw new LiveError("LIVE_CHANGE", `that text is not in ${file}`, { cause: "missing-text" });
    }

    if (old !== "" && current.includes(old, at + 1)) {
      throw new LiveError(
        "LIVE_CHANGE",
        `that text occurs more than once in ${file}. Retry with more surrounding context.`,
      );
    }

    const after =
      old === "" ? current + next : current.slice(0, at) + next + current.slice(at + old.length);

    // Parse checks stay for agent edits, with one exception: when the
    // current text is already broken, an edit that does not parse is still
    // allowed, so the agent can repair it step by step instead of being
    // locked out of the file it broke.
    const problem = LiveProject.checkAgent(file, after, readFiles(this.doc));

    if (problem !== null) {
      throw new LiveError("LIVE_CHANGE", problem);
    }

    // The smallest changes between the two texts, so a person's selection,
    // caret and nearby typing survive as the smallest possible disruption.
    const edits = wholeValues(file, current, diffToEdits(file, current, after));

    const update =
      edits.length === 0
        ? encodeUpdate(new Uint8Array([0, 0]))
        : this.transact(AGENT_ORIGIN, () => {
            applyTextEdits(this.doc, edits, AGENT_ORIGIN);
          });

    return {
      text: `applied as update ${this.clock} in ${file}`,
      update,
      version: this.clock,
    };
  }

  /**
   * One mutation as one coded update: diff against the state vector from
   * before, so the pool persists exactly what the room broadcasts. Sizes
   * follow the mutation, so limits never need a full walk.
   */
  private transact(origin: TransactionOrigin, fn: () => void): string {
    const before = Y.encodeStateVector(this.doc);

    const preExact = this.encodedBytes > MAX_ENCODED_BYTES ? this.measureEncoded() : null;

    let observed;

    try {
      observed = this.observe(() => {
        this.doc.transact(fn, origin);
      });
    } catch (error) {
      // A throwing agent step leaves nothing behind: the partial mutation
      // is undone, so the batch stays atomic even past validation.
      this.rebounder.undo();
      this.rebounder.clear();
      throw error;
    }

    const changed = [...observed.changedPaths];
    const diff = Y.encodeStateAsUpdate(this.doc, before);

    let problem: string | null;

    try {
      problem = this.validateObserved(changed, observed.canvasTouched, diff.length, preExact);
    } catch {
      problem = "the update was rejected";
    }

    if (problem !== null) {
      // The final check still failed (defense in depth past pre-validation):
      // undo everything instead of keeping the partial mutation, and count
      // the residue toward the estimate like any other refused update.
      this.encodedBytes += diff.length;
      this.rebounder.undo();
      this.rebounder.clear();
      throw new LiveError("LIVE_CHANGE", problem);
    }

    this.commitSizes(changed);
    this.rebounder.clear();
    this.clock += 1;

    return encodeUpdate(diff);
  }

  /**
   * Run one mutation and report what it touched: paths whose file entry
   * changed, and whether anything outside the files map changed with it.
   * The flags are read only after the mutation ran: capturing them with
   * the call would freeze the canvas flag at false and skip validation.
   * The listener is one-shot and removed in `finally`, so a throwing
   * mutation cannot misattribute the next one.
   */
  private observe<T>(fn: () => T): { result: T } & Observed {
    const files = this.filesMap();
    const filesObject: object = files;
    const reverse = new Map<Y.Text, string>();

    for (const [path, text] of files) {
      if (text instanceof Y.Text) {
        reverse.set(text, path);
      }
    }

    const changedPaths = new Set<string>();
    let canvasTouched = false;
    let landed = false;

    const listener = (
      _update: Uint8Array,
      _origin: TransactionOrigin,
      _doc: Y.Doc,
      transaction: Y.Transaction,
    ): void => {
      landed = true;

      for (const [type, keys] of transaction.changed) {
        if (type === filesObject) {
          for (const key of keys) {
            if (key !== null) {
              changedPaths.add(key);
            }
          }
        } else if (type instanceof Y.Text && reverse.has(type)) {
          const path = reverse.get(type);

          if (path !== undefined) {
            changedPaths.add(path);
          }
        } else {
          // Anything else changed outside the files map: the canvas, an
          // unknown root, or a text no file points at.
          canvasTouched = true;
        }
      }
    };

    this.doc.on("update", listener);

    let result: T;

    try {
      result = fn();
    } finally {
      this.doc.off("update", listener);
    }

    return { canvasTouched, changedPaths, landed, result };
  }

  /** The files map: values narrow to `Y.Text` with `instanceof` at use. */
  private filesMap(): Y.Map<unknown> {
    return this.doc.getMap(FILES_MAP);
  }

  /**
   * One validation pass over a mutation: limits from the maintained sizes,
   * then the structural allowlist, then the encoded-size bound. Every
   * refusal path undoes the mutation, so the document keeps only what
   * passed all three.
   */
  private validateObserved(
    changed: readonly string[],
    canvasTouched: boolean,
    addedBytes: number,
    preExact: number | null,
  ): string | null {
    const problem = this.checkObserved(changed, canvasTouched);

    if (problem !== null) {
      return problem;
    }

    return this.checkEncoded(addedBytes, preExact);
  }

  /**
   * Limits from the maintained sizes, not a full walk: the count from the
   * live map, the total with the changed paths' deltas, the per-file bound
   * for every changed path that still exists.
   */
  private checkObserved(changed: readonly string[], canvasTouched: boolean): string | null {
    const files = this.filesMap();

    if (files.size > MAX_FILES) {
      return `over ${MAX_FILES} files`;
    }

    if (this.totalWith(changed) > MAX_PROJECT_SIZE) {
      return "over the project size bound";
    }

    for (const path of changed) {
      if (this.lengthOf(path) > MAX_FILE_SIZE) {
        return `${path} is over the file size bound`;
      }
    }

    return this.checkDocument(changed, canvasTouched);
  }

  /** One exact measure of the whole coded document. */
  private measureEncoded(): number {
    const bytes = Y.encodeStateAsUpdate(this.doc).length;
    this.encodedBytes = bytes;

    return bytes;
  }

  /**
   * The encoded-size bound: deleted content, tombstones, refused updates
   * and client ids all live here, past every visible limit. The estimate
   * only gates an exact measure, never a refusal. Past the bound the room
   * flags a snapshot; while still past it, updates that grow the document
   * refuse, but deletions that shrink it always pass, so a normal project
   * (whose visible content encodes far below the bound) can never lock
   * itself.
   */
  private checkEncoded(addedBytes: number, preExact: number | null): string | null {
    this.encodedBytes += addedBytes;

    if (this.encodedBytes <= MAX_ENCODED_BYTES) {
      return null;
    }

    const after = this.measureEncoded();

    if (after <= MAX_ENCODED_BYTES) {
      return null;
    }

    this.compactRequested = true;
    const baseline = preExact ?? this.snapshotExact;

    if (after <= baseline) {
      return null;
    }

    return "the project is over its encoded size bound: delete content to shrink it";
  }

  /**
   * The document's allowlist: exactly what the document may contain, and
   * nothing else. The root holds exactly the files and canvas maps; files
   * hold plain text under allowed paths; the canvas holds arrays of maps
   * with exactly the manifest's fields, checked by the same rules as
   * `parseManifest`. The manifest export and parse stay as the final
   * backstop and run only when the canvas changed: a files-only keystroke
   * cannot have broken it.
   */
  private checkDocument(changed: readonly string[], canvasTouched: boolean): string | null {
    return (
      this.checkRoots() ??
      this.checkFilePaths() ??
      this.checkFileContents(changed) ??
      (canvasTouched ? this.checkCanvas() : null)
    );
  }

  /**
   * The root holds exactly the files and the canvas: an unknown root key
   * is unbounded storage on every join, broadcast and snapshot. An empty
   * unknown root passes: undo empties what a refused update created but
   * cannot remove the root type from the share, and refusing the leftover
   * stub would lock the project on the first hostile root. Emptiness reads
   * liveness flags, never the class: remote-created roots do not share the
   * local constructors.
   */
  private checkRoots(): string | null {
    for (const [key, value] of this.doc.share) {
      if (key === FILES_MAP || key === CANVAS_MAP) {
        continue;
      }

      if (!isEmptyResidue(value)) {
        return `unknown document root ${key}`;
      }
    }

    return null;
  }

  /** Every file is plain text under an allowed path, without case clashes. */
  private checkFilePaths(): string | null {
    const seen = new Map<string, string>();

    for (const [path, value] of this.filesMap()) {
      // Exact types, not instanceof: Y.XmlText passes instanceof Y.Text
      // while carrying formatting and embeds past the text checks.
      if (!isPlainText(value)) {
        return `${path} is not text`;
      }

      const problem = checkProjectPath(path);

      if (problem !== null) {
        return problem;
      }

      const folded = path.toLowerCase();
      const clash = seen.get(folded);

      if (clash !== undefined && clash !== path) {
        return `${path} differs from ${clash} only in case`;
      }

      seen.set(folded, path);
    }

    return null;
  }

  /**
   * The changed files hold only plain strings: no formatting attributes
   * (Y.Text.length does not count them, so they are an unbounded hiding
   * place), no embeds, no nested types, no subdocuments, and no attributes
   * on the text itself (invisible to toDelta, still encoded). Only the
   * files the mutation touched are walked, so a keystroke stays flat in
   * document size.
   */
  private checkFileContents(changed: readonly string[]): string | null {
    const files = this.filesMap();

    for (const path of changed) {
      if (!files.has(path)) {
        continue;
      }

      const value = files.get(path);

      if (!isPlainText(value)) {
        return `${path} is not text`;
      }

      if (liveAttributes(value) !== 0) {
        return `${path} holds more than plain text`;
      }

      for (const op of value.toDelta()) {
        if (op.attributes !== undefined) {
          return `${path} holds more than plain text`;
        }

        try {
          decodeStringField(op.insert);
        } catch {
          return `${path} holds more than plain text`;
        }
      }

      // The name carries the hash: a media path holds exactly the line its
      // name matches, so another picture is always another path.
      if (mediaTypeOf(path) !== null && parseMedia(path, value.toString()) === null) {
        return `${path} does not name its picture or sound`;
      }
    }

    return null;
  }

  /** The canvas holds exactly the two lists of manifest-shaped entries. */
  private checkCanvas(): string | null {
    const canvas = this.doc.getMap(CANVAS_MAP);

    if (!isPlainMap(canvas)) {
      return "the canvas is not a map";
    }

    for (const key of canvas.keys()) {
      if (key !== ARTBOARDS_KEY && key !== CONNECTIONS_KEY) {
        return `unknown canvas key ${key}`;
      }
    }

    const artboards = LiveProject.canvasEntries(canvas, ARTBOARDS_KEY);

    if (artboards === null) {
      return `the canvas ${ARTBOARDS_KEY} is not a list`;
    }

    const connections = LiveProject.canvasEntries(canvas, CONNECTIONS_KEY);

    if (connections === null) {
      return `the canvas ${CONNECTIONS_KEY} is not a list`;
    }

    if (artboards.length > MAX_ARTBOARDS) {
      return `the canvas holds more than ${MAX_ARTBOARDS} artboards`;
    }

    if (connections.length > MAX_CONNECTIONS) {
      return `the canvas holds more than ${MAX_CONNECTIONS} connections`;
    }

    for (const [index, entry] of artboards.entries()) {
      const problem = LiveProject.checkArtboardEntry(entry, index);

      if (problem !== null) {
        return problem;
      }
    }

    const ids = new Set(artboards.map((entry) => entry.get("id")));

    for (const [index, entry] of connections.entries()) {
      const problem = LiveProject.checkConnectionEntry(entry, index, ids);

      if (problem !== null) {
        return problem;
      }
    }

    try {
      parseManifest(exportStudioJson(this.doc));
    } catch (error) {
      return error instanceof Error ? error.message : "the canvas is broken";
    }

    return null;
  }

  /**
   * One canvas list as plain entry maps, or null when it is not a plain
   * list at all. Shared types travel the wire, so anything else refuses.
   */
  private static canvasEntries(canvas: Y.Map<unknown>, key: string): Y.Map<unknown>[] | null {
    const raw = canvas.get(key);

    if (raw === undefined) {
      return [];
    }

    if (!isPlainArray(raw)) {
      return null;
    }

    if (liveAttributes(raw) !== 0) {
      return null;
    }

    const entries: Y.Map<unknown>[] = [];

    for (const entry of raw) {
      if (!isPlainMap(entry)) {
        return null;
      }

      entries.push(entry);
    }

    return entries;
  }

  /** One canvas artboard entry, by the same rules `parseManifest` uses. */
  private static checkArtboardEntry(entry: Y.Map<unknown>, index: number): string | null {
    const where = `canvas artboards[${index}]`;

    for (const key of entry.keys()) {
      if (!Object.hasOwn(ARTBOARD_FIELDS, key)) {
        return `${where} holds unknown field ${key}`;
      }
    }

    return (
      LiveProject.checkArtboardText(entry, where) ??
      LiveProject.checkArtboardGeometry(entry, where) ??
      LiveProject.checkArtboardOptional(entry, where)
    );
  }

  /** One artboard's id, name and file, by the manifest's rules. */
  private static checkArtboardText(entry: Y.Map<unknown>, where: string): string | null {
    const id = stringField(entry, "id");
    const idProblem = id === null ? null : checkId(id);

    if (idProblem !== null || id === null) {
      return `${where} ${idProblem ?? "needs id as a non-empty string"}`;
    }

    const name = stringField(entry, "name");
    const nameProblem = name === null ? null : checkName(name);

    if (nameProblem !== null || name === null) {
      return `${where} ${nameProblem ?? "needs name as a non-empty string"}`;
    }

    const file = stringField(entry, "file");
    const fileProblem = file === null ? null : checkProjectPath(file);

    if (fileProblem !== null || file === null) {
      return `${where} ${fileProblem ?? "needs file as a path inside the project"}`;
    }

    return null;
  }

  /** One artboard's coordinates and size: finite, bounded, positive. */
  private static checkArtboardGeometry(entry: Y.Map<unknown>, where: string): string | null {
    for (const key of ["x", "y", "width", "height"] as const) {
      const value = numberField(entry, key);

      if (value === null) {
        return `${where} needs ${key} as a number`;
      }

      if (Math.abs(value) > MAX_COORD) {
        return `${where} needs ${key} within ±${MAX_COORD}`;
      }
    }

    const width = numberField(entry, "width") ?? 0;
    const height = numberField(entry, "height") ?? 0;

    if (width <= 0 || height <= 0) {
      return `${where} needs width and height above zero`;
    }

    return null;
  }

  /** One artboard's page address and video length, when present. */
  private static checkArtboardOptional(entry: Y.Map<unknown>, where: string): string | null {
    if (entry.has("path")) {
      const path = stringField(entry, "path");
      const problem = path === null ? null : checkPagePath(path);

      if (problem !== null || path === null) {
        return `${where} ${problem ?? "needs path as a page address in the project"}`;
      }
    }

    if (entry.has("duration")) {
      const duration = numberField(entry, "duration");

      if (duration === null || duration <= 0) {
        return `${where} needs duration as a positive number of milliseconds`;
      }
    }

    return null;
  }

  /** One canvas connection entry, by the same rules `parseManifest` uses. */
  private static checkConnectionEntry(
    entry: Y.Map<unknown>,
    index: number,
    ids: ReadonlySet<unknown>,
  ): string | null {
    const where = `canvas connections[${index}]`;

    for (const key of entry.keys()) {
      if (!Object.hasOwn(CONNECTION_FIELDS, key)) {
        return `${where} holds unknown field ${key}`;
      }
    }

    for (const key of ["id", "from", "to"] as const) {
      const value = stringField(entry, key);
      const problem = value === null ? null : checkId(value);

      if (problem !== null || value === null) {
        return `${where} ${problem ?? `needs ${key} as a non-empty string`}`;
      }
    }

    const transition = stringField(entry, "transition");

    const transitionProblem = transition === null ? null : checkName(transition);

    if (transitionProblem !== null || transition === null) {
      return `${where} ${transitionProblem ?? "needs transition as a non-empty string"}`;
    }

    const from = stringField(entry, "from") ?? "";
    const to = stringField(entry, "to") ?? "";

    if (!ids.has(from)) {
      return `${where} points from unknown artboard ${from}`;
    }

    if (!ids.has(to)) {
      return `${where} points to unknown artboard ${to}`;
    }

    return null;
  }

  private lengthOf(path: string): number {
    const text = this.filesMap().get(path);

    return text instanceof Y.Text ? text.length : 0;
  }

  /** The project's size with the `changed` paths counted as they now are. */
  private totalWith(changed: readonly string[]): number {
    return changed.reduce(
      (total, path) => total + this.lengthOf(path) - (this.sizes.get(path) ?? 0),
      this.totalBytes,
    );
  }

  /** Record the sizes the mutation left behind. */
  private commitSizes(changed: readonly string[]): void {
    const files = this.filesMap();
    this.totalBytes = this.totalWith(changed);

    for (const path of changed) {
      if (files.has(path)) {
        this.sizes.set(path, this.lengthOf(path));
      } else {
        this.sizes.delete(path);
      }
    }
  }

  /** Sizes from scratch, after a load or a seed. */
  private rebuildSizes(): void {
    this.sizes.clear();
    this.totalBytes = 0;
    this.commitSizes([...this.filesMap().keys()]);
  }

  /** The version one operation already applied as, or undefined to apply now. */
  private recall(op: string, key: string, args: string): number | undefined {
    if (key === "") {
      return undefined;
    }

    return this.answers.get(`${op}:${key}:${args}`)?.version;
  }

  private remember(op: string, key: string, args: string, version: number): void {
    if (key === "") {
      return;
    }

    const stored = { args, key, op, version };
    this.answers.set(`${op}:${key}:${args}`, stored);
    this.pendingAnswer = stored;

    while (this.answers.size > MAX_IDEMPOTENT_ANSWERS) {
      const [oldest] = this.answers.keys();

      if (oldest === undefined) {
        break;
      }

      this.answers.delete(oldest);
    }
  }

  /**
   * The answer the next store append carries beside its update, if the last
   * turn remembered one. The pool drains it into the same put, so the
   * answer and the update exist together or not at all.
   */
  takePendingAnswer(): StoredAnswer | null {
    const pending = this.pendingAnswer;
    this.pendingAnswer = null;

    return pending;
  }

  /** The last compact answers for the snapshot meta: versions, never files. */
  exportAnswers(): StoredAnswer[] {
    return [...this.answers.values()].slice(-MAX_IDEMPOTENT_ANSWERS);
  }

  /** Answers the store kept across an eviction: retries answer from memory. */
  restoreAnswers(answers: readonly StoredAnswer[]): void {
    for (const raw of answers) {
      let parsed: Schema.Schema.Type<typeof StoredAnswerSchema>;

      try {
        parsed = Schema.decodeUnknownSync(StoredAnswerSchema)(raw);
      } catch {
        continue;
      }

      if (parsed.key === "") {
        continue;
      }

      const { args, key, op, version } = parsed;
      this.answers.set(`${op}:${key}:${args}`, { args, key, op, version });
    }

    while (this.answers.size > MAX_IDEMPOTENT_ANSWERS) {
      const [oldest] = this.answers.keys();

      if (oldest === undefined) {
        break;
      }

      this.answers.delete(oldest);
    }

    this.pendingAnswer = null;
  }

  private static applyCanvasOps(doc: Y.Doc, ops: readonly CanvasOp[]): string | null {
    const canvas = doc.getMap<Y.Array<Y.Map<unknown>>>(CANVAS_MAP);
    const have = canvas.get(ARTBOARDS_KEY);

    const ids = new Set((have?.toArray() ?? []).map((entry) => entry.get("id")));

    // Validate every op before touching the document: a bad op anywhere
    // refuses the whole call instead of applying half of it.
    const problem = LiveProject.checkCanvasOps(ops, ids);

    if (problem !== null) {
      return problem;
    }

    for (const op of ops) {
      LiveProject.runCanvasOp(canvas, op);
    }

    try {
      parseManifest(exportStudioJson(doc));
    } catch (error) {
      return error instanceof Error ? error.message : "the canvas is broken";
    }

    return null;
  }

  private static checkCanvasOps(ops: readonly CanvasOp[], ids: Set<unknown>): string | null {
    for (const op of ops) {
      // Values first, with the manifest's rules: the post-parse below stays
      // unreachable, and a bad value refuses the batch before anything is
      // applied instead of smuggling a broken canvas through a later error.
      const values = LiveProject.checkOpValues(op);

      if (values !== null) {
        return values;
      }

      switch (op.op) {
        case "add": {
          if (ids.has(op.id)) {
            return `artboard ${op.id} is already on the canvas`;
          }

          ids.add(op.id);
          break;
        }

        case "move":
        case "resize":
        case "rename":
        case "set":
        case "remove": {
          if (!ids.has(op.id)) {
            return `no artboard ${op.id} on the canvas`;
          }

          if (op.op === "remove") {
            ids.delete(op.id);
          }

          break;
        }

        default: {
          const exhaustive: never = op;

          return `unknown canvas op: ${JSON.stringify(exhaustive)}`;
        }
      }
    }

    return null;
  }

  /**
   * One canvas op's values, by the same rules `parseManifest` uses: ids,
   * names, paths, finite coordinates in bounds, positive sizes, a positive
   * duration. Runs before anything is applied, so the manifest parse after
   * the batch can only confirm what already passed. Values decode through
   * the schema first, so a hostile caller smuggling a non-string id or a
   * NaN coordinate refuses instead of throwing inside a rule.
   */
  private static checkOpValues(op: CanvasOp): string | null {
    switch (op.op) {
      case "add": {
        return LiveProject.checkAddValues(op);
      }

      case "move": {
        return LiveProject.checkCoordValues("move", [
          ["x", op.x],
          ["y", op.y],
        ]);
      }

      case "resize": {
        return (
          LiveProject.checkCoordValues("resize", [
            ["width", op.width],
            ["height", op.height],
          ]) ?? LiveProject.checkPositiveSize(op, "resize")
        );
      }

      case "rename": {
        const name = opString(op.name);

        if (name === null) {
          return "canvas rename needs name as a non-empty string";
        }

        const problem = checkName(name);

        if (problem !== null) {
          return `canvas rename ${problem}`;
        }

        return null;
      }

      case "set": {
        return checkSetOp(op);
      }

      case "remove": {
        return null;
      }

      default: {
        const exhaustive: never = op;

        return `unknown canvas op: ${JSON.stringify(exhaustive)}`;
      }
    }
  }

  /** One add op's values: id, name, file, geometry and optionals. */
  private static checkAddValues(op: Extract<CanvasOp, { op: "add" }>): string | null {
    const id = opString(op.id);
    const idProblem = id === null ? null : checkId(id);

    if (idProblem !== null || id === null) {
      return `canvas add ${idProblem ?? "needs id as a non-empty string"}`;
    }

    const name = opString(op.name ?? op.id);
    const nameProblem = name === null ? null : checkName(name);

    if (nameProblem !== null || name === null) {
      return `canvas add ${nameProblem ?? "needs name as a non-empty string"}`;
    }

    const file = opString(op.file);
    const fileProblem = file === null ? null : checkProjectPath(file);

    if (fileProblem !== null || file === null) {
      return `canvas add ${fileProblem ?? "needs file as a path inside the project"}`;
    }

    const geometry = LiveProject.checkCoordValues("add", [
      ["x", op.x ?? 0],
      ["y", op.y ?? 0],
      ["width", op.width],
      ["height", op.height],
    ]);

    if (geometry !== null) {
      return geometry;
    }

    const size = LiveProject.checkPositiveSize(op, "add");

    if (size !== null) {
      return size;
    }

    return LiveProject.checkAddOptional(op);
  }

  /** One add op's page address and video length, when present. */
  private static checkAddOptional(op: Extract<CanvasOp, { op: "add" }>): string | null {
    if (op.path !== undefined) {
      const path = opString(op.path);
      const problem = path === null ? null : checkPagePath(path);

      if (problem !== null || path === null) {
        return `canvas add ${problem ?? "needs path as a page address in the project"}`;
      }
    }

    if (op.duration !== undefined) {
      const duration = opNumber(op.duration);

      if (duration === null || duration <= 0) {
        return "canvas add needs duration as a positive number of milliseconds";
      }
    }

    return null;
  }

  /** Coordinates of one op: finite numbers within the canvas bounds. */
  private static checkCoordValues(
    kind: string,
    fields: readonly (readonly [string, number])[],
  ): string | null {
    for (const [key, raw] of fields) {
      const value = opNumber(raw);

      if (value === null) {
        return `canvas ${kind} needs ${key} as a number`;
      }

      if (Math.abs(value) > MAX_COORD) {
        return `canvas ${kind} needs ${key} within ±${MAX_COORD}`;
      }
    }

    return null;
  }

  /** Width and height of one op: above zero. */
  private static checkPositiveSize(
    op: Extract<CanvasOp, { op: "add" } | { op: "resize" }>,
    kind: string,
  ): string | null {
    const width = opNumber(op.width);
    const height = opNumber(op.height);

    if (width === null || height === null || width <= 0 || height <= 0) {
      return `canvas ${kind} needs width and height above zero`;
    }

    return null;
  }

  private static runCanvasOp(canvas: Y.Map<Y.Array<Y.Map<unknown>>>, op: CanvasOp): void {
    let artboards = canvas.get(ARTBOARDS_KEY);

    if (artboards === undefined) {
      artboards = new Y.Array<Y.Map<unknown>>();
      canvas.set(ARTBOARDS_KEY, artboards);
    }

    const entries = artboards.toArray();
    const at = entries.findIndex((entry) => entry.get("id") === op.id);

    switch (op.op) {
      case "add": {
        const map = new Y.Map<unknown>();
        map.set("id", op.id);
        map.set("name", op.name ?? op.id);
        map.set("file", op.file);
        map.set("x", op.x ?? 0);
        map.set("y", op.y ?? 0);
        map.set("width", op.width);
        map.set("height", op.height);

        if (op.path !== undefined) {
          map.set("path", op.path);
        }

        if (op.duration !== undefined) {
          map.set("duration", op.duration);
        }

        artboards.push([map]);
        break;
      }

      case "move": {
        entries[at]?.set("x", op.x);
        entries[at]?.set("y", op.y);
        break;
      }

      case "resize": {
        entries[at]?.set("width", op.width);
        entries[at]?.set("height", op.height);
        break;
      }

      case "rename": {
        entries[at]?.set("name", op.name);
        break;
      }

      case "set": {
        const entry = entries[at];

        if (entry) {
          setArtboard(entry, op);
        }

        break;
      }

      case "remove": {
        artboards.delete(at, 1);
        disconnect(canvas, op.id);
        break;
      }

      default: {
        // Validation above refused every unknown op, so this never runs.
        const exhaustive: never = op;
        throw new Error(`unknown canvas op: ${JSON.stringify(exhaustive)}`);
      }
    }
  }

  /** Limits plus syntax, for agent edits onto text that parses. */
  private static checkAgent(
    file: string,
    text: string,
    files: Record<string, string>,
  ): string | null {
    const limited = LiveProject.checkOne(file, text, files);

    if (limited !== null) {
      return limited;
    }

    const current = files[file] ?? "";

    try {
      checkArtboard(file, text);
    } catch (error) {
      try {
        checkArtboard(file, current);

        return error instanceof Error ? error.message : String(error);
      } catch {
        // The file is already broken: let the repair through.
        return null;
      }
    }

    return null;
  }

  /** Limits only: sizes and counts, never syntax. */
  private static checkOne(
    file: string,
    text: string,
    files: Record<string, string>,
  ): string | null {
    const pathProblem = checkProjectPath(file, Object.keys(files));

    if (pathProblem !== null) {
      return pathProblem;
    }

    // The name carries the hash: a media path holds exactly the line its
    // name matches, and the room's final gate agrees.
    if (mediaTypeOf(file) !== null) {
      return parseMedia(file, text) === null ? `${file} does not name its picture or sound` : null;
    }

    if (Object.keys(files).length + (files[file] === undefined ? 1 : 0) > MAX_FILES) {
      return `over ${MAX_FILES} files`;
    }

    let total = 0;

    for (const [path, entry] of Object.entries(files)) {
      total += path === file ? text.length : entry.length;
    }

    if (files[file] === undefined) {
      total += text.length;
    }

    if (total > MAX_PROJECT_SIZE) {
      return "over the project size bound";
    }

    if (text.length > MAX_FILE_SIZE) {
      return `${file} is over the file size bound`;
    }

    return null;
  }
}

/** Seed a fresh document from files, importing a legacy `studio.json`. */
export const seedDoc = (doc: Y.Doc, files: Record<string, string>): void => {
  const taken = new Set<string>();

  for (const path of Object.keys(files)) {
    if (path === "studio.json") {
      continue;
    }

    const problem = checkProjectPath(path, taken);

    if (problem !== null) {
      throw new LiveError("LIVE_CHANGE", problem);
    }

    taken.add(path);
  }

  doc.transact(() => {
    for (const [path, text] of Object.entries(files)) {
      if (path === "studio.json") {
        continue;
      }

      textOf(doc, path).insert(0, text);
    }

    const exported = files["studio.json"];

    if (exported !== undefined) {
      try {
        importManifest(doc, parseManifest(exported));
      } catch {
        // A broken manifest seeds an empty canvas; the file stays readable
        // through the files map until someone fixes it.
      }
    }
  });
};
