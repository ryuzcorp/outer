import {
  AGENT_ORIGIN,
  LOCAL_ORIGIN,
  applyCanvasOps,
  applyTextEdits,
  decodeCaret,
  decodeUpdate,
  encodeCaret,
  encodeDiff,
  encodeState,
  encodeUpdate,
  exportStudioJson,
  filesOf,
  readFiles,
  readManifest,
  textOf,
} from "./doc.ts";
import type { CanvasOp, TransactionOrigin } from "./doc.ts";
import { ClientHistory, applyRecordedTextEdits, snapshotBoard, snapshotFields } from "./history.ts";
import type { HistoryItem } from "./history.ts";
import { checkProjectPath } from "./paths.ts";
import type { Artboard, Selection, TextEdit } from "./types.ts";
/**
 * The browser side of a live project, with no framework: one `Y.Doc` per
 * project, standard Yjs sync (state vectors and updates) over the existing
 * WebSocket, and local edits that apply at once. After a reconnect both
 * sides exchange state vectors and converge: no pending lists, no ids, no
 * revisions to track, no salvage.
 *
 * Undo and redo run through `Y.UndoManager`: one tracks only this client's
 * transactions, so undo never touches anyone else's typing, and a second
 * one tracks only agent transactions, so a later step can offer "undo what
 * the agent did". Presence travels on the existing messages, with the
 * caret as a relative position so it stays put while others edit.
 *
 * Character merges are the known limit of any CRDT text: two people
 * replacing the same value at the same moment keep both inserts (typing
 * `12px` over a selected `10px` while the agent writes `10px` can land
 * `10px12px`). With one person and one agent that moment needs both to
 * rewrite the same value within one sync round trip, and the property
 * panel reads the current text before writing a whole value, so it lands
 * as one replacement the person can see and undo. When the merged source
 * no longer parses, the compile guard below keeps the last version that
 * compiled and says so, instead of flashing a broken canvas.
 */
import * as Y from "yjs";

import { resolveImport } from "../project.ts";
import { MAX_SHOT_CHARS, MAX_SHOT_MISSING, parseServer } from "./protocol.ts";
import type { ClientMessage, PresenceSelection, ServerMessage } from "./protocol.ts";

export type ClientStatus = "connecting" | "open" | "retrying" | "closed";

export interface PresenceView {
  readonly connection: string;
  readonly author: string;
  readonly selection: PresenceSelection;
}

/** The canvas in one picture, and the artboards it could not show as they are now. */
export interface Shot {
  readonly missing: readonly string[];
  readonly png: string;
}

export interface ClientEvents {
  /** Fresh changes from someone else, with the files they touched (none when only the canvas changed). */
  readonly onRemote?: (files: readonly string[]) => void;
  /** A versioned update landed (join checkpoint or broadcast). */
  readonly onVersion?: (version: number) => void;
  /** Who is present and what they select, carets resolved locally. */
  readonly onPresence?: (entries: readonly PresenceView[]) => void;
  /**
   * The server refused one of our updates and answered with its state
   * instead. Our text stays in our document; deleting the offending part
   * converges us again. Resending the same update refuses the same way,
   * without ever disconnecting us.
   */
  readonly onError?: (reason: string) => void;
  /** Informational notice from undo/redo when someone else changed a range since. */
  readonly onNote?: (message: string) => void;
  /** The socket moved: the editor shows a line only while it is down. */
  readonly onStatus?: (status: ClientStatus) => void;
  /**
   * The room cut this socket with 4001 after it had opened: the session
   * ended (signed out, revoked, deleted) under a working connection.
   * Reconnecting would only knock again, so the page stashes anything
   * unsent and signs in again, landing back on the same project. Never
   * fires for a 4001 before the first open: that only sets the status to
   * closed, so a refused page never loops.
   */
  readonly onAuthLost?: () => void;
}

/** Test seam: override the reconnect delay (production uses backoff). */
export interface ClientOptions {
  readonly retryDelay?: (attempt: number) => number;
  /**
   * How often to announce the state vector while open, so a dropped
   * message heals on the next beat instead of diverging forever. Tests
   * set this to 0; production uses fifteen seconds.
   */
  readonly heartbeatMs?: number;
  /**
   * Open the socket: the default builds a plain WebSocket, which is all a
   * browser tab needs (cookies and Origin ride along). Node harnesses pass
   * a factory that attaches the session cookie and Origin headers.
   */
  readonly createWebSocket?: (url: string) => WebSocket;
}

/** A user callback threw while hearing about an update: log the message. */
const reportLiveError = (failure: { message: string }): void => {
  console.error(failure.message);
};

const backoff = (attempt: number): number =>
  Math.min(10_000, 200 * 2 ** attempt) * (0.5 + Math.random() * 0.5);

/**
 * A multiplicative hash over code points: cheap change detection for the
 * guard. Collisions only cause an extra parse check, never a wrong answer.
 */
const hashText = (text: string): number => {
  let hash = 0x81_1c_9d_c5;

  for (const char of text) {
    hash = Math.imul(hash + (char.codePointAt(0) ?? 0), 0x01_00_01_93);
  }

  return ((hash % 4_294_967_296) + 4_294_967_296) % 4_294_967_296;
};

/** The relative modules a file imports or re-exports. */
const RELATIVE_IMPORT = /\b(?:from|import)\s*\(?\s*["'](?<specifier>\.[^"']*)["']/gu;

/** The coded form of an empty update: nothing to send. */
const EMPTY_UPDATE = "AAA=";

/** True when two state vectors name the same structs. */
const vectorsEqual = (left: Uint8Array, right: Uint8Array): boolean =>
  left.length === right.length && left.every((byte, index) => byte === right[index]);

export class StudioClient {
  /** The shared document. Local edits land here first, at once. */
  readonly doc = new Y.Doc();
  /** Short per-tab tag so concurrent authors never choose the same generated name. */
  readonly tag: string;

  private socket: WebSocket | null = null;
  private attempt = 0;
  private wanted = false;
  /** This client's own origin: undo tracks only these transactions. */
  private readonly origin = `${LOCAL_ORIGIN}:${crypto.randomUUID()}`;
  private readonly history: ClientHistory;
  private readonly agentUndo: Y.UndoManager;
  private lastUndoNote: string | null = null;
  /** The vector the server has acknowledged, as far as we know. */
  private sentVector: Uint8Array = Y.encodeStateVector(this.doc);
  /**
   * The last update sent but not yet echoed back. State vectors count
   * insertions only, so a delete the network swallowed leaves no trace in
   * either vector: until its echo arrives the heartbeat resends it
   * verbatim, even when the vectors match.
   */
  private lastSent: string | null = null;
  /** True while applying the echo of our own send: not a remote change. */
  private echoing = false;
  /** Local edits made while the socket is down. Flushed on reconnect. */
  private dirtyWhileDown = false;
  /** True once a socket has opened: a later 4001 ended a live session. */
  private everOpen = false;
  /**
   * No version announced yet: the join's full state still counts as new,
   * so the first sync renders even when the room holds version 0.
   */
  private version = -1;
  private selection: Selection = null;
  /**
   * The room's welcome names this socket's connection: presence entries
   * under it are our own and never reach the editor. Null before the
   * first welcome (local documents never get one), where nothing filters.
   */
  private ownConnection: string | null = null;
  private provide: ((maxBytes: number) => Promise<Shot>) | null = null;
  private checker: ((file: string, text: string) => string | null) | null = null;
  private readonly hashes = new Map<string, number>();
  private readonly good = new Map<string, string>();
  private readonly bad = new Map<string, string>();
  private readonly events: ClientEvents;
  private readonly url: string;
  private readonly project: string;
  private readonly retryDelay: (attempt: number) => number;
  private readonly heartbeatMs: number;
  private readonly createSocket: (url: string) => WebSocket;
  private heartbeatTimer: ReturnType<typeof setTimeout> | undefined;

  constructor(
    url: string,
    project: string,
    events: ClientEvents = {},
    options: ClientOptions = {},
  ) {
    this.url = url;
    this.project = project;
    this.events = events;
    this.tag = crypto.randomUUID().replaceAll("-", "").slice(0, 6);
    this.retryDelay = options.retryDelay ?? backoff;
    this.heartbeatMs = options.heartbeatMs ?? 15_000;
    this.createSocket = options.createWebSocket ?? ((socketUrl) => new WebSocket(socketUrl));
    this.history = new ClientHistory(this.doc, this.origin);
    this.agentUndo = new Y.UndoManager(this.doc, {
      trackedOrigins: new Set([AGENT_ORIGIN]),
    });
    this.doc.on("update", (update: Uint8Array, origin) => {
      this.afterUpdate(update, origin);
    });
    this.refreshGuard();
  }

  /** The last version the server announced; informational only. */
  get currentVersion(): number {
    return this.version;
  }

  /** This socket's connection id, once the room welcomed it; null before. */
  get connectionId(): string | null {
    return this.ownConnection;
  }

  /** Updates made offline and not yet synced. */
  get pendingCount(): number {
    return this.dirtyWhileDown ? 1 : 0;
  }

  /** The current files, for rendering. */
  get view(): ReadonlyMap<string, string> {
    return new Map(Object.entries(readFiles(this.doc)));
  }

  /**
   * What the canvas shows: current text, or the last text that compiled
   * when the merged source stopped parsing. The person always edits the
   * current text; the canvas never flashes a broken build.
   */
  renderFiles(): Map<string, string> {
    const out = new Map<string, string>();

    for (const [path, text] of filesOf(this.doc)) {
      const current = text.toString();
      out.set(path, this.bad.has(path) ? (this.good.get(path) ?? current) : current);
    }

    return out;
  }

  /** The canvas as `studio.json`, for rendering. */
  canvasJson(): string {
    return exportStudioJson(this.doc);
  }

  /** Why the last undo or redo skipped part of a step, or null when nothing was skipped. */
  get undoNote(): string | null {
    return this.lastUndoNote;
  }

  /** The last text of `file` that passed the checker, if any. */
  lastGood(file: string): string | null {
    return this.good.get(file) ?? null;
  }

  /**
   * Why the canvas may show an older file: the merged source stopped
   * parsing. Null when everything compiles. The checker error already
   * names the file and position (`file: message (line:col)`), so the note
   * strips that prefix instead of printing the file twice.
   */
  get compileNote(): string | null {
    const [first] = this.bad.entries();

    if (first === undefined) {
      return null;
    }

    const [path, reason] = first;
    const bare = reason.startsWith(`${path}: `) ? reason.slice(path.length + 2) : reason;
    const position = /^(?<message>.*)\s+\((?<line>\d+)(?::\d+)?\)\s*$/u.exec(bare);
    const line = position?.groups?.line;
    const message = (position?.groups?.message ?? bare).trim().replace(/\.+$/u, "");

    if (line === undefined || message === "") {
      return `${path} has an error: ${bare}. The canvas shows its last working version.`;
    }

    return `${path} has an error on line ${line}: ${message}. The canvas shows its last working version.`;
  }

  connect(): void {
    this.wanted = true;
    this.attempt = 0;
    this.open();
  }

  close(): void {
    this.wanted = false;
    clearTimeout(this.heartbeatTimer);
    this.heartbeatTimer = undefined;
    this.socket?.close();
    this.socket = null;
    this.setStatus("closed");
  }

  /**
   * The coded update the server has not confirmed, or null when fully
   * synced. `sentVector` advances when an edit is sent, so the unacked
   * part is the last send (cleared by its echo) plus anything newer.
   * After a 4001 the page stashes this and signs in again; the fresh page
   * applies it back, so no typed text dies with the session. Merging is
   * idempotent, so an echo lost in flight applies twice harmlessly.
   */
  unsentUpdate(): string | null {
    const updates: Uint8Array[] = [];

    if (this.lastSent !== null) {
      updates.push(decodeUpdate(this.lastSent));
    }

    const diff = encodeDiff(this.doc, this.sentVector);

    if (diff !== EMPTY_UPDATE && diff !== this.lastSent) {
      updates.push(decodeUpdate(diff));
    }

    if (updates.length === 0) {
      return null;
    }

    return encodeUpdate(Y.mergeUpdates(updates));
  }

  /**
   * Apply a stashed unsent update on the fresh page; false when it is not
   * one. Exactly-once delivery is the caller's job: read the stash,
   * drop it, then apply.
   */
  applyUnsent(coded: string): boolean {
    try {
      Y.applyUpdate(this.doc, decodeUpdate(coded), this.origin);
    } catch {
      return false;
    }

    this.flush();

    return true;
  }

  /** Tell the editor the socket moved; a throwing listener must not break sync. */
  private setStatus(status: ClientStatus): void {
    try {
      this.events.onStatus?.(status);
    } catch (error) {
      reportLiveError(error instanceof Error ? error : new Error(String(error)));
    }
  }

  /** Offer screenshots to MCP: `provide` renders the canvas as a PNG data URL of at most `maxBytes`. */
  provideShots(provide: (maxBytes: number) => Promise<Shot>): void {
    this.provide = provide;
    this.sendPresence();
  }

  setSelection(selection: Selection): void {
    this.selection = selection;
    this.sendPresence();
  }

  /**
   * Send edits against the current document. They apply locally at once,
   * inside one transaction, and the coded diff follows over the socket (or
   * waits for the reconnect). The promise settles once sent, with the last
   * version the server announced.
   */
  submitEdits(edits: readonly TextEdit[]): Promise<{ version: number }> {
    if (edits.length > 0) {
      const recorded = applyRecordedTextEdits(this.doc, edits, this.origin);
      this.history.record(recorded);
      this.lastUndoNote = null;
      this.flush();
    }

    return Promise.resolve({ version: this.version });
  }

  /**
   * Fill a fresh local document with the initial project: loading is not
   * an edit, so the fill runs under the local origin (no remote arrival,
   * no promotion, no reload) and both undo stacks are cleared afterwards.
   * Live projects never fill here: the room seeds them at provision, so a
   * tab only ever renders and edits what the document already holds.
   */
  seed(fill: (doc: Y.Doc) => void): void {
    this.doc.transact(() => {
      fill(this.doc);
    }, this.origin);
    this.history.clear();
    this.agentUndo.clear();
    this.lastUndoNote = null;
    this.flush();
  }

  /**
   * Apply an outside (agent) text edit, as a received room update arrives:
   * one transaction under the agent origin, no flush back to the room.
   * The agent UndoManager tracks it and remote listeners hear it, exactly
   * like a wire delivery. True when anything applied.
   */
  submitAgentEdits(edits: readonly TextEdit[]): boolean {
    if (edits.length === 0) {
      return false;
    }

    this.doc.transact(() => {
      applyTextEdits(this.doc, edits, AGENT_ORIGIN);
    }, AGENT_ORIGIN);

    return true;
  }

  /**
   * Apply outside (agent) canvas ops, as a received room update arrives:
   * validated first under the agent origin, no flush back to the room.
   * Null when applied; a refusal names why and changes nothing.
   */
  submitAgentCanvasOps(ops: readonly CanvasOp[]): string | null {
    if (ops.length === 0) {
      return null;
    }

    let problem: string | null = null;
    const before = Y.encodeStateVector(this.doc);

    this.doc.transact(() => {
      problem = applyCanvasOps(this.doc, ops, AGENT_ORIGIN);
    }, AGENT_ORIGIN);

    if (problem === null) {
      return null;
    }

    if (!vectorsEqual(before, Y.encodeStateVector(this.doc))) {
      this.agentUndo.undo();
    }

    return problem;
  }

  /** Whether the person has anything to undo or redo right now. */
  canUndo(): boolean {
    return this.history.canUndo();
  }

  canRedo(): boolean {
    return this.history.canRedo();
  }

  /** Whether the agent has done anything undoable since this tab opened. */
  canUndoAgent(): boolean {
    return this.agentUndo.canUndo();
  }

  /**
   * Start a drag: the moves that follow stay one undo step, apart from
   * whatever the person typed just before grabbing the artboard.
   */
  beginDrag(): void {
    this.history.stopCapturing();
  }

  /**
   * Send canvas ops against the current document: moves, resizes, adds.
   * Validates first and applies in one transaction; a refusal changes
   * nothing and names why. The caller throttles drags to ~20/s; every
   * call inside one drag merges into a single undo step.
   */
  submitCanvasOps(ops: readonly CanvasOp[]): string | null {
    if (ops.length === 0) {
      return null;
    }

    const beforeOps = this.snapshotCanvasOps(ops);
    let problem: string | null = null;

    this.doc.transact(() => {
      problem = applyCanvasOps(this.doc, ops, this.origin);
    }, this.origin);

    if (problem === null) {
      const items = this.finishCanvasOps(ops, beforeOps);
      const coalesce = ops.length === 1 && (ops[0]?.op === "move" || ops[0]?.op === "resize");
      this.history.record(items, coalesce);
      this.lastUndoNote = null;
      this.flush();
    }

    return problem;
  }

  /** A new file as the person's own change; answers why not, or null. */
  createFile(file: string, text: string): string | null {
    return this.step(
      () => this.insertFile(file, text),
      () => [{ content: text, file, kind: "createFile" }],
    );
  }

  /** Remove a file nothing uses any more; answers why not, or null. */
  removeFile(file: string): string | null {
    const existing = filesOf(this.doc).get(file);

    if (existing === undefined) {
      return `no file ${file} in the project`;
    }

    const user = this.userOf(file);

    if (user !== null) {
      return `${file} is still used by ${user}`;
    }

    const content = existing.toString();
    let detached: ReturnType<ClientHistory["detachFile"]> = [];

    return this.step(
      () => {
        detached = this.history.detachFile(file);
        filesOf(this.doc).delete(file);

        return null;
      },
      () => [{ content, detached, file, kind: "deleteFile" }],
    );
  }

  /** A new artboard with its new file, undone together in one step. */
  addArtboard({
    artboard,
    source,
  }: {
    readonly artboard: Artboard;
    readonly source: string;
  }): string | null {
    const problem = this.newFileProblem(artboard.file);

    return (
      problem ??
      this.step(
        () =>
          applyCanvasOps(this.doc, [{ op: "add", ...artboard }], this.origin) ??
          this.insertFile(artboard.file, source),
        () => [
          {
            artboard,
            file: { content: source, path: artboard.file },
            kind: "addBoard",
          },
        ],
      )
    );
  }

  /**
   * Remove an artboard, and its file when no other artboard or file uses
   * it, in one undo step.
   */
  removeArtboard(id: string): string | null {
    const snap = snapshotBoard(this.doc, id);

    if (snap === null) {
      return `no artboard ${id} on the canvas`;
    }

    const used = this.userOf(snap.artboard.file, id) !== null;

    const removedContent = used
      ? null
      : (filesOf(this.doc).get(snap.artboard.file)?.toString() ?? null);

    let detached: ReturnType<ClientHistory["detachFile"]> = [];

    return this.step(
      () => {
        const problem = applyCanvasOps(this.doc, [{ id, op: "remove" }], this.origin);

        if (problem === null && !used) {
          detached = this.history.detachFile(snap.artboard.file);
          filesOf(this.doc).delete(snap.artboard.file);
        }

        return problem;
      },
      () => [
        removedContent === null
          ? {
              artboard: snap.artboard,
              connections: snap.connections,
              index: snap.index,
              kind: "removeBoard",
            }
          : {
              artboard: snap.artboard,
              connections: snap.connections,
              file: { content: removedContent, detached, path: snap.artboard.file },
              index: snap.index,
              kind: "removeBoard",
            },
      ],
    );
  }

  /** Undo the person's last change; false when nothing in the document changed. */
  undo(): boolean {
    if (!this.history.canUndo()) {
      return false;
    }

    const { changed, skipped } = this.history.undo(this.checker);
    this.lastUndoNote = skipped ? "Someone changed this since, so undo left it." : null;

    if (skipped) {
      this.notifyNote(this.lastUndoNote ?? "");
    }

    if (changed) {
      this.flush();
    }

    return changed;
  }

  /** Redo an undone person change; false when nothing in the document changed. */
  redo(): boolean {
    if (!this.history.canRedo()) {
      return false;
    }

    const { changed, skipped } = this.history.redo(this.checker);
    this.lastUndoNote = skipped ? "Someone changed this since, so redo left it." : null;

    if (skipped) {
      this.notifyNote(this.lastUndoNote ?? "");
    }

    if (changed) {
      this.flush();
    }

    return changed;
  }

  /** Undo the agent's last change; false when there is nothing to undo. */
  undoAgent(): boolean {
    if (!this.agentUndo.canUndo()) {
      return false;
    }

    this.agentUndo.undo();
    this.flush();

    return true;
  }

  /**
   * Check every changed file with `check`: null clears it. The canvas keeps
   * the last text that passed and `compileNote` names what did not.
   */
  setChecker(check: ((file: string, text: string) => string | null) | null): void {
    this.checker = check;
    this.hashes.clear();
    this.good.clear();
    this.bad.clear();
    this.refreshGuard();
  }

  private notifyNote(message: string): void {
    try {
      this.events.onNote?.(message);
    } catch (error) {
      reportLiveError(error instanceof Error ? error : new Error(String(error)));
    }
  }

  private snapshotCanvasOps(ops: readonly CanvasOp[]): (HistoryItem | null)[] {
    return ops.map((op): HistoryItem | null => {
      switch (op.op) {
        case "move": {
          const before = snapshotFields(this.doc, op.id, ["x", "y"]);

          return before === null
            ? null
            : { after: { x: op.x, y: op.y }, before, id: op.id, keys: ["x", "y"], kind: "fields" };
        }

        case "resize": {
          const before = snapshotFields(this.doc, op.id, ["width", "height"]);

          return before === null
            ? null
            : {
                after: { height: op.height, width: op.width },
                before,
                id: op.id,
                keys: ["width", "height"],
                kind: "fields",
              };
        }

        case "rename": {
          const before = snapshotFields(this.doc, op.id, ["name"]);

          return before === null
            ? null
            : { after: { name: op.name }, before, id: op.id, keys: ["name"], kind: "fields" };
        }

        case "set": {
          const before = snapshotFields(this.doc, op.id, ["path", "duration"]);

          return before === null
            ? null
            : { after: before, before, id: op.id, keys: ["path", "duration"], kind: "fields" };
        }

        case "add": {
          const artboard: Artboard = {
            file: op.file,
            height: op.height,
            id: op.id,
            name: op.name ?? op.id,
            width: op.width,
            x: op.x ?? 0,
            y: op.y ?? 0,
            ...(op.path === undefined ? null : { path: op.path }),
            ...(op.duration === undefined ? null : { duration: op.duration }),
          };

          return { artboard, kind: "addBoard" };
        }

        case "remove": {
          const snap = snapshotBoard(this.doc, op.id);

          return snap === null
            ? null
            : {
                artboard: snap.artboard,
                connections: snap.connections,
                index: snap.index,
                kind: "removeBoard",
              };
        }

        default: {
          const exhaustive: never = op;
          throw new Error(`unknown canvas op: ${JSON.stringify(exhaustive)}`);
        }
      }
    });
  }

  private finishCanvasOps(
    ops: readonly CanvasOp[],
    snapshots: readonly (HistoryItem | null)[],
  ): HistoryItem[] {
    const items: HistoryItem[] = [];

    for (const [index, op] of ops.entries()) {
      const snap = snapshots[index];

      if (snap === null || snap === undefined) {
        continue;
      }

      if (op.op === "set" && snap.kind === "fields") {
        const after = snapshotFields(this.doc, op.id, ["path", "duration"]);

        if (after !== null) {
          items.push({ ...snap, after });
        }
      } else {
        items.push(snap);
      }
    }

    return items;
  }

  /**
   * One change of the person's own that undoes by itself, apart from the
   * typing just before and after it.
   */
  private step(change: () => string | null, record: () => readonly HistoryItem[]): string | null {
    let problem: string | null = null;
    this.history.stopCapturing();

    this.doc.transact(() => {
      problem = change();
    }, this.origin);

    if (problem === null) {
      this.history.record(record());
      this.history.stopCapturing();
      this.lastUndoNote = null;
      this.flush();
    }

    return problem;
  }

  private newFileProblem(file: string): string | null {
    const files = filesOf(this.doc);

    return files.has(file) ? `${file} already exists` : checkProjectPath(file, [...files.keys()]);
  }

  private insertFile(file: string, text: string): string | null {
    const problem = this.newFileProblem(file);

    if (problem === null) {
      textOf(this.doc, file).insert(0, text);
    }

    return problem;
  }

  /** What still needs `file`: an artboard other than `except`, or a file. */
  private userOf(file: string, except?: string): string | null {
    const board = readManifest(this.doc).artboards.find(
      (entry) => entry.file === file && entry.id !== except,
    );

    if (board !== undefined) {
      return `the artboard ${board.name}`;
    }

    const files = this.view;

    for (const [path, text] of files) {
      for (const match of text.matchAll(RELATIVE_IMPORT)) {
        const specifier = match.groups?.["specifier"] ?? "";

        if (path !== file && resolveImport(files, path, specifier) === file) {
          return path;
        }
      }
    }

    return null;
  }

  private open(): void {
    if (!this.wanted) {
      return;
    }

    // The session rides the upgrade's cookie, checked before the socket is
    // accepted: the first message is already sync, never an auth exchange.
    const socket = this.createSocket(`${this.url}/${this.project}`);

    this.socket = socket;
    this.setStatus(this.attempt === 0 ? "connecting" : "retrying");

    socket.addEventListener("open", () => {
      this.attempt = 0;
      this.everOpen = true;
      this.send({ sv: this.codedVector(), type: "sync.sv" });
      this.sendPresence();
      this.flush();
      this.beat();
      this.setStatus("open");
    });

    socket.addEventListener("message", (event) => {
      let message: ServerMessage;

      try {
        // SAFETY: the room speaks JSON text messages; a binary frame throws
        // in JSON.parse or parseServer and is ignored below.
        message = parseServer(JSON.parse(event.data as string));
      } catch {
        return;
      }

      try {
        void this.onServer(message);
      } catch (error) {
        reportLiveError(error instanceof Error ? error : new Error(String(error)));
      }
    });

    socket.addEventListener("close", (event) => {
      if (this.socket !== socket) {
        return;
      }

      this.socket = null;
      clearTimeout(this.heartbeatTimer);
      this.heartbeatTimer = undefined;

      // The room is gone for this session (signed out, revoked, deleted):
      // reconnecting would only knock again, so this close is final.
      // Past a working connection the page stashes and signs in again
      // through onAuthLost; before the first open that would loop, so
      // only the status moves.
      if (event instanceof CloseEvent && event.code === 4001) {
        this.wanted = false;

        if (this.everOpen) {
          try {
            this.events.onAuthLost?.();
          } catch (error) {
            reportLiveError(error instanceof Error ? error : new Error(String(error)));
          }
        }

        this.setStatus("closed");

        return;
      }

      if (this.wanted) {
        const delay = this.retryDelay(this.attempt);
        this.attempt += 1;
        this.setStatus("retrying");
        setTimeout(() => this.open(), delay);
      }
    });
  }

  private async onServer(message: ServerMessage): Promise<void> {
    switch (message.type) {
      case "sync.sv": {
        const diff = encodeDiff(this.doc, decodeUpdate(message.sv));

        if (diff !== EMPTY_UPDATE) {
          this.send({ type: "sync.update", update: diff });
        }

        break;
      }

      case "sync.update": {
        this.onUpdate(message.update, message.version, message.origin ?? null);
        break;
      }

      case "presence.list": {
        this.events.onPresence?.(
          message.presence
            .filter((entry) => entry.connection !== this.ownConnection)
            .map((entry) => ({
              author: entry.presence.author,
              connection: entry.connection,
              selection: this.resolveSelection(entry.presence.selection),
            })),
        );

        break;
      }

      case "welcome": {
        // The initial presence announcement already went out with the
        // join; this only teaches the filter which entry is ours.
        this.ownConnection = message.connection;

        break;
      }

      case "shot.request": {
        if (this.provide !== null) {
          try {
            const { missing, png } = await this.provide((MAX_SHOT_CHARS * 3) / 4);
            this.send({
              id: message.id,
              missing: missing.slice(0, MAX_SHOT_MISSING),
              png,
              type: "shot.result",
            });
          } catch (error) {
            reportLiveError(error instanceof Error ? error : new Error(String(error)));
            this.send({ id: message.id, type: "shot.result" });
          }
        }

        break;
      }

      case "error": {
        // The server refused an update and sent its state alongside:
        // merge it, keep our text, and tell the editor why.
        try {
          this.events.onError?.(message.reason);
        } catch (error) {
          reportLiveError(error instanceof Error ? error : new Error(String(error)));
        }

        break;
      }

      default: {
        const exhaustive: never = message;
        throw new Error(`unknown live event: ${JSON.stringify(exhaustive)}`);
      }
    }
  }

  /**
   * One adopted update: version first, then the document. The room echoes
   * every adopted update back to its author, and the echo arrives silently
   * instead of reloading and reshooting the editor's own edit.
   */
  private onUpdate(update: string, version: number | undefined, origin: string | null): void {
    // The echo is the acknowledgement, so a matching echo confirms the
    // send and arrives silently: the editor already applied these changes.
    const echo = update === this.lastSent;

    if (echo) {
      this.lastSent = null;
    }

    // The version lands before the update applies: the document's update
    // event fires synchronously inside applyUpdate, and its listeners
    // (arrivals, presence) read the version of this update.
    if (version !== undefined && version > this.version) {
      this.version = version;

      if (!echo) {
        try {
          this.events.onVersion?.(version);
        } catch (error) {
          reportLiveError(error instanceof Error ? error : new Error(String(error)));
        }
      }
    }

    // Origins the sender tagged survive the room: agent updates apply
    // under the agent origin so the agent UndoManager tracks them.
    this.echoing = echo;

    try {
      Y.applyUpdate(this.doc, decodeUpdate(update), origin);
    } finally {
      this.echoing = false;
    }

    // What just landed no longer needs sending: the next flush diffs
    // against this vector, so an idle tab stays silent instead of
    // re-sending its own echoes on every beat.
    this.sentVector = Y.encodeStateVector(this.doc);
  }

  private afterUpdate(_update: Uint8Array, origin: TransactionOrigin): void {
    const changed: string[] = [];
    const files = filesOf(this.doc);

    for (const [path, text] of files) {
      const hash = hashText(text.toString());

      if (this.hashes.get(path) !== hash) {
        this.hashes.set(path, hash);
        changed.push(path);
      }
    }

    for (const path of this.hashes.keys()) {
      if (!files.has(path)) {
        this.hashes.delete(path);
        changed.push(path);
      }
    }

    this.refreshGuard(changed);

    // Our own keystrokes, our own undos and the echo of our own sends are
    // not remote; everything else (agent edits, other people) is.
    const local = this.echoing || origin === this.origin || origin === this.agentUndo;

    // Without a changed file it is the canvas: an artboard added, moved or
    // resized by someone else.
    if (!local) {
      try {
        this.events.onRemote?.(changed);
      } catch (error) {
        reportLiveError(error instanceof Error ? error : new Error(String(error)));
      }
    }
  }

  /** Re-check changed files; the canvas keeps the last that compiled. */
  private refreshGuard(changed?: readonly string[]): void {
    if (this.checker === null) {
      this.good.clear();
      this.bad.clear();

      for (const [path, text] of filesOf(this.doc)) {
        this.good.set(path, text.toString());
      }

      return;
    }

    const files = filesOf(this.doc);
    const targets = changed ?? [...files.keys()];

    for (const path of targets) {
      const text = files.get(path);

      if (text === undefined) {
        this.good.delete(path);
        this.bad.delete(path);
        continue;
      }

      const have = text.toString();

      if (this.good.get(path) === have) {
        this.bad.delete(path);
        continue;
      }

      const reason = this.checker(path, have);

      if (reason === null) {
        this.good.set(path, have);
        this.bad.delete(path);
      } else {
        this.bad.set(path, reason);
      }
    }

    for (const path of this.good.keys()) {
      if (!files.has(path)) {
        this.good.delete(path);
      }
    }

    for (const path of this.bad.keys()) {
      if (!files.has(path)) {
        this.bad.delete(path);
      }
    }
  }

  private resolveSelection(selection: PresenceSelection): PresenceSelection {
    if (selection === null || selection.element === undefined) {
      return selection;
    }

    const { element } = selection;

    if (element.rel === undefined) {
      return selection;
    }

    return {
      artboard: selection.artboard,
      element: {
        file: element.file,
        offset: decodeCaret(this.doc, element.file, element.rel, element.offset),
      },
    };
  }

  private sendPresence(): void {
    if (this.socket === null || this.socket.readyState !== WebSocket.OPEN) {
      return;
    }

    const { selection } = this;

    // The room stamps authorship from the connection: a tab that claims a
    // name would have it dropped by the server's schema, so do not send one.
    this.send({
      selection:
        selection !== null && selection.element !== undefined
          ? {
              artboard: selection.artboard,
              element: {
                file: selection.element.file,
                offset: selection.element.offset,
                rel:
                  encodeCaret(this.doc, selection.element.file, selection.element.offset) ??
                  undefined,
              },
            }
          : selection,
      shots: this.provide !== null,
      type: "presence.set",
    });
  }

  private flush(): void {
    if (this.socket === null || this.socket.readyState !== WebSocket.OPEN) {
      this.dirtyWhileDown = true;

      return;
    }

    try {
      // The unacked update goes first, verbatim: the fresh diff below is
      // coded against vectors that advanced past it at send time, so it no
      // longer names its inserts, while the delete set rides along either
      // way. Resends merge idempotently; the echo clears them. A refused
      // update the sender never hears back about can only land through
      // this resend, never through a vector round trip.
      if (this.lastSent !== null) {
        this.send({ type: "sync.update", update: this.lastSent });
      }

      const diff = encodeDiff(this.doc, this.sentVector);

      if (diff === EMPTY_UPDATE) {
        this.dirtyWhileDown = false;

        return;
      }

      if (diff !== this.lastSent) {
        this.send({ type: "sync.update", update: diff });
      }

      this.sentVector = Y.encodeStateVector(this.doc);
      this.lastSent = diff;
      this.dirtyWhileDown = false;
    } catch {
      this.dirtyWhileDown = true;
    }
  }

  private codedVector(): string {
    return encodeUpdate(Y.encodeStateVector(this.doc));
  }

  /**
   * Announce the state vector on a beat: whoever misses something answers
   * with it, so a message the network swallowed heals without a
   * reconnect. The beat reschedules itself while the socket stays open.
   */
  private beat(): void {
    clearTimeout(this.heartbeatTimer);

    this.heartbeatTimer = setTimeout(() => {
      if (this.wanted && this.socket?.readyState === WebSocket.OPEN) {
        this.send({ sv: this.codedVector(), type: "sync.sv" });

        // After unconfirmed edits the beat carries the full diff, not just
        // the vector: a delete the server never adopted is invisible to a
        // vector comparison, and its echo may itself have been lost.
        if (this.lastSent !== null) {
          this.flush();
        }
      }

      this.beat();
    }, this.heartbeatMs);
  }

  private send(message: ClientMessage): void {
    this.socket?.send(JSON.stringify(message));
  }
}

/** The whole coded document, for tests that seed a client from storage. */
export const snapshotOf = (client: StudioClient): string => encodeState(client.doc);
