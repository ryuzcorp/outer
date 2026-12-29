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
import { checkProjectPath } from "./paths.ts";
import type { Artboard, Selection, TextEdit } from "./types.ts";
import { takeBack } from "./undo-guard.ts";
import { undoManager } from "./undo-manager.ts";
import { wholeValues } from "./values.ts";
/**
 * The browser side of a live project, with no framework: one `Y.Doc` per
 * project, standard Yjs sync (state vectors and updates) over the existing
 * WebSocket, and local edits that apply at once. Each local change stays in
 * an outbox until the room echoes it, and is sent with what its author had
 * seen; a reconnect exchanges state vectors and sends the outbox again.
 *
 * Undo and redo run through `Y.UndoManager`: one tracks only this client's
 * transactions, so undo never touches anyone else's typing, and a second
 * one tracks only agent transactions, so a later step can offer "undo what
 * the agent did". Presence travels on the existing messages, with the
 * caret as a relative position so it stays put while others edit.
 *
 * A change inside a value replaces the whole value, so the room can tell two
 * changes of one value apart and leaves the later one out. When the merged
 * source no longer parses, the compile guard below keeps the last version
 * that compiled and says so, instead of flashing a broken canvas.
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
  /**
   * The room left out a change that carried words the person typed: the
   * editor offers them to copy, since the document no longer holds them.
   */
  readonly onLostText?: (reason: string, text: string) => void;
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

/** One local change on its way to the room. */
interface Outgoing {
  update: Uint8Array;
  /** What the author had seen; null when the change is older than the tab. */
  readonly since: Uint8Array | null;
  /** An undo or redo puts earlier text back rather than writing new text. */
  restores: boolean;
  /** The one text it changed, if it changed nothing else. */
  readonly text: Y.Text | null;
  /** Words the person typed that this change carries. */
  typed: readonly string[];
  /** The undo step it is part of; null for an undo or redo. */
  readonly step: object | null;
  /** Once sent: the room echoes exactly this. */
  coded: string | null;
  /** On its way; an entry that is not goes with the next flush. */
  sent: boolean;
  /** Waited for a connection: goes at a pace the room accepts. */
  held: boolean;
}

/** Changes waiting for the room are kept apart up to this many. */
const MAX_OUTBOX = 500;

/** Held changes leave under the room's rate, leaving room for live ones. */
const HELD_PER_SECOND = 20;
const HELD_BURST = 40;

/** Make one change of two: the room then judges them together. */
const join = (first: Outgoing, next: Outgoing): void => {
  first.update = Y.mergeUpdates([first.update, next.update]);
  first.restores ||= next.restores;
  first.held ||= next.held;
  first.typed = [...first.typed, ...next.typed];
};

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
  private readonly localUndo: Y.UndoManager;
  private readonly agentUndo: Y.UndoManager;
  private lastUndoNote: string | null = null;
  /**
   * Local changes the room has not echoed back, oldest first. Each is one
   * change as its author made it, resent until it comes back, so a message
   * the network swallowed is not lost, deletions included.
   */
  private outbox: Outgoing[] = [];
  /** The words the change being made carries. */
  private typing: readonly string[] = [];
  /** The words of the change last echoed: a left-out note is about that one. */
  private echoedTyped: readonly string[] = [];
  /** Held changes allowed out right now, and when that was last counted. */
  private allowance = HELD_BURST;
  private countedAt = Date.now();
  private paceTimer: ReturnType<typeof setTimeout> | undefined;
  /** True while applying the echo of our own send: not a remote change. */
  private echoing = false;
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
    this.localUndo = undoManager(this.doc, new Set([this.origin]));
    this.agentUndo = undoManager(this.doc, new Set([AGENT_ORIGIN]));
    this.doc.on("update", (update: Uint8Array, origin, _doc, transaction) => {
      // Agent changes applied here stand for the room's; nothing to send.
      if (transaction.local && origin !== AGENT_ORIGIN) {
        const restores = origin === this.localUndo || origin === this.agentUndo;
        const [only, ...others] = transaction.changed.keys();

        this.queue({
          restores,
          since: Y.encodeStateVector(transaction.beforeState),
          step: restores ? null : (this.localUndo.undoStack.at(-1) ?? null),
          text: others.length === 0 && only instanceof Y.Text ? only : null,
          typed: this.typing,
          update,
        });
      }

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
    return this.outbox.some(({ sent }) => !sent) ? 1 : 0;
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

  /** Why the last undo or redo left its step alone, or null when it did not. */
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
    clearTimeout(this.paceTimer);
    this.heartbeatTimer = undefined;
    this.socket?.close();
    this.socket = null;
    this.setStatus("closed");
  }

  /**
   * The coded update the server has not confirmed, or null when fully
   * synced. After a 4001 the page stashes this and signs in again; the
   * fresh page applies it back, so no typed text dies with the session.
   * Merging is idempotent, so an echo lost in flight applies twice harmlessly.
   */
  unsentUpdate(): string | null {
    return this.outbox.length === 0
      ? null
      : encodeUpdate(Y.mergeUpdates(this.outbox.map(({ update }) => update)));
  }

  /**
   * Apply a stashed unsent update on the fresh page; false when it is not
   * one. Exactly-once delivery is the caller's job: read the stash,
   * drop it, then apply.
   */
  applyUnsent(coded: string): boolean {
    let update: Uint8Array;

    try {
      update = decodeUpdate(coded);
      Y.applyUpdate(this.doc, update, this.origin);
    } catch {
      return false;
    }

    // Stashed before the sign-in: nothing says what its author had seen.
    this.outbox.push({
      coded: null,
      held: false,
      restores: true,
      sent: false,
      since: null,
      step: null,
      text: null,
      typed: [],
      update,
    });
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
   * waits for the reconnect). `typed` is the words the person typed, if the
   * edits carry any. The promise settles once sent, with the last version the
   * server announced.
   */
  submitEdits(edits: readonly TextEdit[], typed?: string): Promise<{ version: number }> {
    if (edits.length > 0) {
      this.typing = typed === undefined || typed === "" ? [] : [typed];

      try {
        this.doc.transact(() => {
          applyTextEdits(this.doc, this.whole(edits), this.origin);
        }, this.origin);
      } finally {
        this.typing = [];
      }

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
    this.localUndo.clear();
    this.agentUndo.clear();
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
    return this.localUndo.canUndo();
  }

  canRedo(): boolean {
    return this.localUndo.canRedo();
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
    this.localUndo.stopCapturing();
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

    let problem: string | null = null;
    const before = Y.encodeStateVector(this.doc);

    this.doc.transact(() => {
      problem = applyCanvasOps(this.doc, ops, this.origin);
    }, this.origin);

    if (problem === null) {
      this.flush();
    } else if (!vectorsEqual(before, Y.encodeStateVector(this.doc))) {
      // Backstop: validation runs before anything is applied, so a
      // refusal that still mutated the document is a validation bug.
      // Roll that step back instead of leaving a broken doc behind.
      this.localUndo.undo();
    }

    return problem;
  }

  /** A new file as the person's own change; answers why not, or null. */
  createFile(file: string, text: string): string | null {
    return this.step(() => this.insertFile(file, text));
  }

  /** Remove a file nothing uses any more; answers why not, or null. */
  removeFile(file: string): string | null {
    if (!filesOf(this.doc).has(file)) {
      return `no file ${file} in the project`;
    }

    const user = this.userOf(file);

    if (user !== null) {
      return `${file} is still used by ${user}`;
    }

    return this.step(() => {
      filesOf(this.doc).delete(file);

      return null;
    });
  }

  /**
   * New files, removed files and text edits as the person's own change, in
   * one undo step. A media line is never rewritten through here, only
   * added whole or removed whole; the room still refuses what it dislikes.
   * Answers why not, or null. Nothing applies on a refusal.
   */
  applyFileStep({
    create,
    edits,
    remove,
  }: {
    readonly create: readonly { readonly file: string; readonly text: string }[];
    readonly edits: readonly TextEdit[];
    readonly remove: readonly string[];
  }): string | null {
    for (const { file } of create) {
      const problem = this.newFileProblem(file);

      if (problem !== null) {
        return problem;
      }
    }

    for (const file of remove) {
      if (!filesOf(this.doc).has(file)) {
        return `no file ${file} in the project`;
      }
    }

    const from = this.outbox.length;
    const before = Y.encodeStateVector(this.doc);
    this.localUndo.stopCapturing();

    let problem: string | null = null;

    this.doc.transact(() => {
      for (const file of remove) {
        filesOf(this.doc).delete(file);
      }

      for (const { file, text } of create) {
        if (problem === null) {
          problem = this.insertFile(file, text);
        }
      }

      if (problem === null && edits.length > 0) {
        applyTextEdits(this.doc, this.whole(edits), this.origin);
      }
    }, this.origin);

    // The step's own edits may repoint the last importer away: judge the
    // removals by the files as the step leaves them, not as they were.
    if (problem === null) {
      for (const file of remove) {
        const user = this.userOf(file);

        if (user !== null) {
          problem = `${file} is still used by ${user}`;

          break;
        }
      }
    }

    if (problem === null) {
      this.localUndo.stopCapturing();
      this.flush();
    } else if (!vectorsEqual(before, Y.encodeStateVector(this.doc))) {
      this.localUndo.undo();
      this.joinFrom(from);
    }

    return problem;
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
      )
    );
  }

  /**
   * Remove an artboard, and its file when no other artboard or file uses
   * it, in one undo step.
   */
  removeArtboard(id: string): string | null {
    const board = readManifest(this.doc).artboards.find((entry) => entry.id === id);

    if (board === undefined) {
      return `no artboard ${id} on the canvas`;
    }

    const used = this.userOf(board.file, id) !== null;

    return this.step(() => {
      const problem = applyCanvasOps(this.doc, [{ id, op: "remove" }], this.origin);

      if (problem === null && !used) {
        filesOf(this.doc).delete(board.file);
      }

      return problem;
    });
  }

  /** Undo the person's last change; false when nothing in the document changed. */
  undo(): boolean {
    return this.revert(this.localUndo, "undo", this.doc.clientID);
  }

  /** Redo an undone person change; false when nothing in the document changed. */
  redo(): boolean {
    return this.revert(this.localUndo, "redo", this.doc.clientID);
  }

  /** Undo the agent's last change; false when nothing in the document changed. */
  undoAgent(): boolean {
    return this.revert(this.agentUndo, "undo", null);
  }

  private revert(manager: Y.UndoManager, direction: "redo" | "undo", own: number | null): boolean {
    const from = this.outbox.length;
    const result = takeBack(manager, direction, own);
    // An undo that had to be put back goes as one change, never half.
    this.joinFrom(from);
    this.lastUndoNote =
      result === "left" ? `Someone changed this since, so ${direction} left it.` : null;
    this.flush();

    return result === "done";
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

  /**
   * One change of the person's own that undoes by itself, apart from the
   * typing just before and after it.
   */
  private step(change: () => string | null): string | null {
    let problem: string | null = null;
    const before = Y.encodeStateVector(this.doc);
    const from = this.outbox.length;
    this.localUndo.stopCapturing();

    this.doc.transact(() => {
      problem = change();
    }, this.origin);

    if (problem === null) {
      this.localUndo.stopCapturing();
      this.flush();
    } else if (!vectorsEqual(before, Y.encodeStateVector(this.doc))) {
      this.localUndo.undo();
      this.joinFrom(from);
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
      this.resend();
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
        // What is on its way is resent until echoed. Anything else the room
        // lacks, like a refused change since fixed, goes as one difference.
        if (this.outbox.length === 0 && this.roomLacks(decodeUpdate(message.sv))) {
          this.send({
            type: "sync.update",
            update: encodeDiff(this.doc, decodeUpdate(message.sv)),
          });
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
        this.onRefused(message.reason, message.left ?? false);
        break;
      }

      default: {
        const exhaustive: never = message;
        throw new Error(`unknown live event: ${JSON.stringify(exhaustive)}`);
      }
    }
  }

  /**
   * The server refused an update and sent its state alongside: merge it, keep
   * our text, and tell the editor why.
   */
  private onRefused(reason: string, leftOut: boolean): void {
    const lost = leftOut ? this.echoedTyped.join("\n") : "";
    this.echoedTyped = [];

    // A change left out is already settled. Otherwise the room refused one,
    // and what went with it builds on it.
    if (!leftOut) {
      this.outbox = this.outbox.filter(({ sent }) => !sent);
    }

    try {
      this.events.onError?.(reason);

      if (lost !== "") {
        this.events.onLostText?.(reason, lost);
      }
    } catch (error) {
      reportLiveError(error instanceof Error ? error : new Error(String(error)));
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
    const echoed = this.outbox.filter(({ coded }) => coded === update);
    const echo = echoed.length > 0;

    if (echo) {
      this.outbox = this.outbox.filter(({ coded }) => coded !== update);
      // The room sends a left-out note right after the echo it is about.
      this.echoedTyped = echoed.flatMap(({ typed }) => typed);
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
    const local =
      this.echoing ||
      origin === this.origin ||
      origin === this.localUndo ||
      origin === this.agentUndo;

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

  /** `edits` with every change inside a value widened to the whole value. */
  private whole(edits: readonly TextEdit[]): TextEdit[] {
    return [...new Set(edits.map(({ file }) => file))].flatMap((file) =>
      wholeValues(
        file,
        filesOf(this.doc).get(file)?.toString() ?? "",
        edits.filter((edit) => edit.file === file),
      ),
    );
  }

  private queue(
    change: Pick<Outgoing, "restores" | "since" | "step" | "text" | "typed" | "update">,
  ): void {
    const offline = this.socket?.readyState !== WebSocket.OPEN;
    const next: Outgoing = { ...change, coded: null, held: offline, sent: false };
    const last = this.outbox.at(-1);

    // Offline typing into one text gathers per undo step, not per keystroke.
    if (
      offline &&
      last?.coded === null &&
      next.text !== null &&
      next.step !== null &&
      last.text === next.text &&
      last.step === next.step
    ) {
      join(last, next);

      return;
    }

    this.outbox.push(next);

    if (this.outbox.length > MAX_OUTBOX) {
      this.joinOldest();
    }
  }

  /** Gather what was queued from `from` on into one change. */
  private joinFrom(from: number): void {
    const [first, ...rest] = this.outbox.splice(from);

    if (first) {
      for (const next of rest) {
        join(first, next);
      }

      this.outbox.push(first);
    }
  }

  /** Make room: join the oldest unsent neighbors that change the same text. */
  private joinOldest(): void {
    const at = this.outbox.findIndex((entry, index) => {
      const next = this.outbox[index + 1];

      return entry.coded === null && next?.coded === null && next.text === entry.text;
    });

    const first = this.outbox[at];
    const next = this.outbox[at + 1];

    if (first && next) {
      join(first, next);
      this.outbox.splice(at + 1, 1);
    }
  }

  /** Send what is not on its way, oldest first, each as a change of its own. */
  private flush(): void {
    clearTimeout(this.paceTimer);

    for (const entry of this.outbox) {
      if (this.socket?.readyState !== WebSocket.OPEN) {
        return;
      }

      if (entry.sent) {
        continue;
      }

      const wait = entry.held ? this.takeAllowance() : 0;

      if (wait > 0) {
        this.paceTimer = setTimeout(() => this.flush(), wait);

        return;
      }

      entry.coded ??= encodeUpdate(entry.update);
      entry.sent = true;
      this.sendChange(entry);
    }
  }

  /** Zero when one more held change may go now, else how long to wait. */
  private takeAllowance(): number {
    const now = Date.now();
    const gained = ((now - this.countedAt) / 1000) * HELD_PER_SECOND;
    this.allowance = Math.min(HELD_BURST, this.allowance + gained);
    this.countedAt = now;

    if (this.allowance < 1) {
      return Math.ceil(((1 - this.allowance) * 1000) / HELD_PER_SECOND);
    }

    this.allowance -= 1;

    return 0;
  }

  /** Send again what was never confirmed. */
  private resend(): void {
    for (const entry of this.outbox) {
      if (entry.sent) {
        entry.sent = false;
        entry.held = true;
      }
    }

    this.flush();
  }

  private sendChange({ coded, restores, since }: Outgoing): void {
    try {
      this.send({
        restores: restores || undefined,
        since: since === null ? undefined : encodeUpdate(since),
        type: "sync.update",
        update: coded ?? "",
      });
    } catch {
      // The socket is closing: the next open resends it.
    }
  }

  /** Whether the room is missing anything this document has. */
  private roomLacks(vector: Uint8Array): boolean {
    const theirs = Y.decodeStateVector(vector);

    return [...Y.decodeStateVector(Y.encodeStateVector(this.doc))].some(
      ([client, clock]) => (theirs.get(client) ?? 0) < clock,
    );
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

        // A delete the server never adopted is invisible to a vector
        // comparison, and its echo may itself have been lost.
        this.resend();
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
