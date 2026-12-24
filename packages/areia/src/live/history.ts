/**
 * Per-client undo and redo backed by relative positions and exact content
 * checks. Every step records the exact ranges and text (or canvas fields)
 * this tab wrote; when someone else changed a range since, undo or redo
 * leaves that part alone instead of mixing two values or breaking syntax.
 */
import * as Y from "yjs";

import {
  ARTBOARDS_KEY,
  CANVAS_MAP,
  CONNECTIONS_KEY,
  applyTextEdits,
  disconnect,
  filesOf,
  readManifest,
  textOf,
} from "./doc.ts";
import type { TransactionOrigin } from "./doc.ts";
import type { Artboard, ArtboardConnection, TextEdit } from "./types.ts";

const MAX_STEPS = 500;

/** A hunk on the other stack that sat inside a range we just deleted or replaced. */
interface CapturedHunk {
  readonly hunk: TextHunk;
  /** Which edit in the enclosing item restores the text containing `hunk`. */
  readonly editIndex: number;
  /** Offset of `hunk` from the start of that restored text. */
  readonly offset: number;
  readonly length: number;
}

/** A hunk detached when an entire file was deleted, restored when the file returns. */
interface DetachedFileHunk {
  readonly hunk: TextHunk;
  readonly oStart: number;
  readonly oEnd: number;
  readonly iStart: number | null;
  readonly iEnd: number | null;
}

/** A single contiguous replacement recorded with relative positions. */
interface TextHunk {
  readonly previous: string;
  readonly written: string;
  outerStart: Y.RelativePosition;
  outerEnd: Y.RelativePosition;
  innerStart: Y.RelativePosition | null;
  innerEnd: Y.RelativePosition | null;
  /** True while this hunk is parked on an enclosing edit or deleted file. */
  captured: boolean;
  readonly beforeChar: string;
  readonly afterChar: string;
}

interface BoardFields {
  readonly x?: number;
  readonly y?: number;
  readonly width?: number;
  readonly height?: number;
  readonly name?: string;
  readonly path?: string | undefined;
  readonly duration?: number | undefined;
}

type FieldKey = keyof BoardFields;

interface FileSnapshot {
  readonly path: string;
  readonly content: string;
  readonly detached?: readonly DetachedFileHunk[];
}

export type HistoryItem =
  | {
      readonly kind: "text";
      readonly file: string;
      readonly hunks: readonly TextHunk[];
      readonly captured?: readonly CapturedHunk[];
    }
  | { readonly kind: "createFile"; readonly file: string; readonly content: string }
  | {
      readonly kind: "deleteFile";
      readonly file: string;
      readonly content: string;
      readonly detached?: readonly DetachedFileHunk[];
    }
  | { readonly kind: "addBoard"; readonly artboard: Artboard; readonly file?: FileSnapshot }
  | {
      readonly kind: "removeBoard";
      readonly artboard: Artboard;
      readonly index: number;
      readonly connections: readonly ArtboardConnection[];
      readonly file?: FileSnapshot;
    }
  | {
      readonly kind: "fields";
      readonly id: string;
      readonly keys: readonly FieldKey[];
      readonly before: BoardFields;
      readonly after: BoardFields;
    };

interface HistoryStep {
  items: HistoryItem[];
}

export interface StepOutcome {
  readonly changed: boolean;
  readonly skipped: boolean;
}

const SAFE_BEFORE_END = /[\n,;>({\s]$/u;
const SAFE_AFTER_START = /^[\n,;<\s]/u;

const absIndex = (doc: Y.Doc, ytext: Y.Text, rel: Y.RelativePosition): number | null => {
  const pos = Y.createAbsolutePositionFromRelativePosition(rel, doc);

  return pos !== null && pos.type === ytext ? pos.index : null;
};

/** Anchor `hunk` onto `[start, end)` of `ytext`. */
const anchorHunk = (hunk: TextHunk, ytext: Y.Text, start: number, end: number): void => {
  const len = ytext.length;
  const from = Math.max(0, Math.min(start, len));
  const to = Math.max(from, Math.min(end, len));

  hunk.outerStart = Y.createRelativePositionFromTypeIndex(ytext, from, -1);
  hunk.outerEnd = Y.createRelativePositionFromTypeIndex(ytext, to, 0);
  hunk.innerStart = to > from ? Y.createRelativePositionFromTypeIndex(ytext, from, 0) : null;
  hunk.innerEnd = to > from ? Y.createRelativePositionFromTypeIndex(ytext, to, -1) : null;
  hunk.captured = false;
};

/** Build a `TextHunk` right after `written` has landed at `[start, start + written.length)`. */
const makeHunk = (
  ytext: Y.Text,
  text: string,
  start: number,
  previous: string,
  written: string,
): TextHunk => {
  const end = start + written.length;

  return {
    afterChar: written === "" ? text.slice(end, end + 1) : "",
    beforeChar: written === "" && start > 0 ? text.slice(start - 1, start) : "",
    captured: false,
    innerEnd: written.length > 0 ? Y.createRelativePositionFromTypeIndex(ytext, end, -1) : null,
    innerStart: written.length > 0 ? Y.createRelativePositionFromTypeIndex(ytext, start, 0) : null,
    outerEnd: Y.createRelativePositionFromTypeIndex(ytext, end, 0),
    outerStart: Y.createRelativePositionFromTypeIndex(ytext, start, -1),
    previous,
    written,
  };
};

/** Check whether `hunk.written` still sits verbatim between its inner anchors with safe boundaries. */
const resolveInner = (
  doc: Y.Doc,
  ytext: Y.Text,
  current: string,
  hunk: TextHunk,
  outer: { readonly start: number; readonly end: number },
): { readonly start: number; readonly end: number } | null => {
  if (hunk.innerStart === null || hunk.innerEnd === null) {
    return null;
  }

  const iStart = absIndex(doc, ytext, hunk.innerStart);
  const iEnd = absIndex(doc, ytext, hunk.innerEnd);

  if (
    iStart === null ||
    iEnd === null ||
    iStart > iEnd ||
    outer.start > iStart ||
    iEnd > outer.end ||
    current.slice(iStart, iEnd) !== hunk.written
  ) {
    return null;
  }

  const prefix = current.slice(outer.start, iStart);
  const suffix = current.slice(iEnd, outer.end);

  const prefixOk =
    prefix === "" ||
    (SAFE_BEFORE_END.test(prefix) && /^[\s,<]/u.test(hunk.written)) ||
    (hunk.written.startsWith(",") && prefix.startsWith(","));

  const suffixOk =
    suffix === "" ||
    (SAFE_AFTER_START.test(suffix) && (/[\n,;>]$/u.test(hunk.written) || suffix.startsWith(",")));

  return prefixOk && suffixOk ? { end: iEnd, start: iStart } : null;
};

/** Resolve `hunk` to its current `[start, end)` span, or null if someone else changed it. */
const resolveHunk = (
  doc: Y.Doc,
  ytext: Y.Text,
  current: string,
  hunk: TextHunk,
): { readonly start: number; readonly end: number } | null => {
  if (hunk.captured) {
    return null;
  }

  const oStart = absIndex(doc, ytext, hunk.outerStart);
  const oEnd = absIndex(doc, ytext, hunk.outerEnd);

  if (oStart === null || oEnd === null || oStart > oEnd) {
    return null;
  }

  if (hunk.written === "") {
    if (oStart !== oEnd) {
      return null;
    }

    if (hunk.beforeChar !== "" && current.slice(oStart - 1, oStart) !== hunk.beforeChar) {
      return null;
    }

    if (hunk.afterChar !== "" && current.slice(oEnd, oEnd + 1) !== hunk.afterChar) {
      return null;
    }

    return { end: oEnd, start: oStart };
  }

  if (current.slice(oStart, oEnd) === hunk.written) {
    return { end: oEnd, start: oStart };
  }

  return resolveInner(doc, ytext, current, hunk, { end: oEnd, start: oStart });
};

/** Apply `edits` to `doc` under `origin` and return one history item per touched file. */
export const applyRecordedTextEdits = (
  doc: Y.Doc,
  edits: readonly TextEdit[],
  origin: TransactionOrigin,
): HistoryItem[] => {
  const grouped = new Map<string, TextEdit[]>();

  for (const edit of edits) {
    grouped.set(edit.file, [...(grouped.get(edit.file) ?? []), edit]);
  }

  const items: HistoryItem[] = [];

  doc.transact(() => {
    for (const [file, rawEdits] of grouped) {
      const ytext = textOf(doc, file);
      const before = ytext.toString();
      const ascending = rawEdits.toSorted((a, b) => a.start - b.start || a.end - b.end);
      const previousParts = ascending.map((edit) => before.slice(edit.start, edit.end));

      // Apply descending so earlier offsets stay valid.
      for (const edit of ascending.toReversed()) {
        ytext.delete(edit.start, edit.end - edit.start);
        ytext.insert(edit.start, edit.insert);
      }

      const after = ytext.toString();
      const hunks: TextHunk[] = [];
      let delta = 0;

      for (const [index, edit] of ascending.entries()) {
        const newStart = edit.start + delta;
        const previous = previousParts[index] ?? "";
        hunks.push(makeHunk(ytext, after, newStart, previous, edit.insert));
        delta += edit.insert.length - (edit.end - edit.start);
      }

      items.push({ file, hunks, kind: "text" });
    }
  }, origin);

  return items;
};

const artboardsList = (doc: Y.Doc): Y.Array<Y.Map<unknown>> => {
  const canvas = doc.getMap<Y.Array<Y.Map<unknown>>>(CANVAS_MAP);
  const existing = canvas.get(ARTBOARDS_KEY);

  if (existing !== undefined) {
    return existing;
  }

  const fresh = new Y.Array<Y.Map<unknown>>();
  canvas.set(ARTBOARDS_KEY, fresh);

  return fresh;
};

const connectionsList = (doc: Y.Doc): Y.Array<Y.Map<unknown>> => {
  const canvas = doc.getMap<Y.Array<Y.Map<unknown>>>(CANVAS_MAP);
  const existing = canvas.get(CONNECTIONS_KEY);

  if (existing !== undefined) {
    return existing;
  }

  const fresh = new Y.Array<Y.Map<unknown>>();
  canvas.set(CONNECTIONS_KEY, fresh);

  return fresh;
};

const artboardEntryAt = (
  doc: Y.Doc,
  id: string,
): { readonly index: number; readonly entry: Y.Map<unknown> } | null => {
  const list = artboardsList(doc);

  for (let index = 0; index < list.length; index += 1) {
    const entry = list.get(index);

    if (entry.get("id") === id) {
      return { entry, index };
    }
  }

  return null;
};

/** Capture a snapshot of one artboard's current fields for history recording. */
export const snapshotFields = (
  doc: Y.Doc,
  id: string,
  _keys: readonly FieldKey[],
): BoardFields | null => {
  const board = readManifest(doc).artboards.find((entry) => entry.id === id);

  if (board === undefined) {
    return null;
  }

  return {
    duration: board.duration,
    height: board.height,
    name: board.name,
    path: board.path,
    width: board.width,
    x: board.x,
    y: board.y,
  };
};

const writeFields = (
  entry: Y.Map<unknown>,
  keys: readonly FieldKey[],
  values: BoardFields,
): void => {
  for (const key of keys) {
    const value = values[key];

    if (value === undefined) {
      entry.delete(key);
    } else {
      entry.set(key, value);
    }
  }
};

const fieldsMatch = (
  entry: Y.Map<unknown>,
  keys: readonly FieldKey[],
  expected: BoardFields,
): boolean =>
  keys.every((key) => {
    const current = entry.has(key) ? entry.get(key) : undefined;

    return current === expected[key];
  });

const boardMatches = (entry: Y.Map<unknown>, expected: Artboard): boolean =>
  entry.get("id") === expected.id &&
  entry.get("name") === expected.name &&
  entry.get("file") === expected.file &&
  entry.get("x") === expected.x &&
  entry.get("y") === expected.y &&
  entry.get("width") === expected.width &&
  entry.get("height") === expected.height &&
  (entry.has("path") ? entry.get("path") : undefined) === expected.path &&
  (entry.has("duration") ? entry.get("duration") : undefined) === expected.duration;

const makeBoardMap = (artboard: Artboard): Y.Map<unknown> => {
  const map = new Y.Map<unknown>();
  map.set("id", artboard.id);
  map.set("name", artboard.name);
  map.set("file", artboard.file);
  map.set("x", artboard.x);
  map.set("y", artboard.y);
  map.set("width", artboard.width);
  map.set("height", artboard.height);

  if (artboard.path !== undefined) {
    map.set("path", artboard.path);
  }

  if (artboard.duration !== undefined) {
    map.set("duration", artboard.duration);
  }

  return map;
};

const sameKeyList = (left: readonly FieldKey[], right: readonly FieldKey[]): boolean =>
  left.length === right.length && left.every((key, index) => key === right[index]);

/** Capture an artboard, its index and its connections before removing it. */
export const snapshotBoard = (
  doc: Y.Doc,
  id: string,
): {
  readonly artboard: Artboard;
  readonly index: number;
  readonly connections: readonly ArtboardConnection[];
} | null => {
  const manifest = readManifest(doc);
  const index = manifest.artboards.findIndex((entry) => entry.id === id);
  const artboard = manifest.artboards[index];

  if (artboard === undefined) {
    return null;
  }

  const connections = manifest.connections.filter((link) => link.from === id || link.to === id);

  return { artboard, connections, index };
};

export class ClientHistory {
  private readonly doc: Y.Doc;
  private readonly origin: TransactionOrigin;
  private undoStack: HistoryStep[] = [];
  private redoStack: HistoryStep[] = [];
  private open = false;

  constructor(doc: Y.Doc, origin: TransactionOrigin) {
    this.doc = doc;
    this.origin = origin;
  }

  canUndo(): boolean {
    return this.undoStack.length > 0;
  }

  canRedo(): boolean {
    return this.redoStack.length > 0;
  }

  clear(): void {
    this.undoStack = [];
    this.redoStack = [];
    this.open = false;
  }

  stopCapturing(): void {
    this.open = false;
  }

  /**
   * Snapshot every currently live hunk in `file` across both stacks right
   * before `file` is deleted, marking them captured so a later restore of
   * `file` re-anchors them onto the new `Y.Text`.
   */
  detachFile(file: string): DetachedFileHunk[] {
    const ytext = filesOf(this.doc).get(file);

    if (ytext === undefined) {
      return [];
    }

    const detached: DetachedFileHunk[] = [];

    for (const stack of [this.undoStack, this.redoStack]) {
      for (const step of stack) {
        for (const item of step.items) {
          if (item.kind !== "text" || item.file !== file) {
            continue;
          }

          for (const hunk of item.hunks) {
            if (hunk.captured) {
              continue;
            }

            const oStart = absIndex(this.doc, ytext, hunk.outerStart);
            const oEnd = absIndex(this.doc, ytext, hunk.outerEnd);

            if (oStart !== null && oEnd !== null) {
              hunk.captured = true;
              detached.push({
                hunk,
                iEnd: hunk.innerEnd === null ? null : absIndex(this.doc, ytext, hunk.innerEnd),
                iStart:
                  hunk.innerStart === null ? null : absIndex(this.doc, ytext, hunk.innerStart),
                oEnd,
                oStart,
              });
            }
          }
        }
      }
    }

    return detached;
  }

  /** Re-anchor hunks previously detached when `file` was deleted. */
  private reattachFile(file: string, detached: readonly DetachedFileHunk[] | undefined): void {
    if (detached === undefined || detached.length === 0) {
      return;
    }

    const ytext = filesOf(this.doc).get(file);

    if (ytext === undefined) {
      return;
    }

    const len = ytext.length;

    for (const { hunk, iEnd, iStart, oEnd, oStart } of detached) {
      hunk.outerStart = Y.createRelativePositionFromTypeIndex(ytext, Math.min(oStart, len), -1);
      hunk.outerEnd = Y.createRelativePositionFromTypeIndex(ytext, Math.min(oEnd, len), 0);
      hunk.innerStart =
        iStart !== null && iStart <= len
          ? Y.createRelativePositionFromTypeIndex(ytext, iStart, 0)
          : null;
      hunk.innerEnd =
        iEnd !== null && iEnd <= len
          ? Y.createRelativePositionFromTypeIndex(ytext, iEnd, -1)
          : null;
      hunk.captured = false;
    }
  }

  /**
   * Find live hunks on `stack` inside `file` that sit within one of the
   * ranges `edits` is about to replace, and park them so the inverse step
   * restores their exact positions when it runs later.
   */
  private captureNestedHunks(
    stack: readonly HistoryStep[],
    file: string,
    ytext: Y.Text,
    current: string,
    edits: readonly TextEdit[],
  ): CapturedHunk[] {
    const captured: CapturedHunk[] = [];

    for (const step of stack) {
      for (const item of step.items) {
        if (item.kind !== "text" || item.file !== file) {
          continue;
        }

        for (const hunk of item.hunks) {
          if (hunk.captured) {
            continue;
          }

          const span = resolveHunk(this.doc, ytext, current, hunk);

          if (span === null) {
            continue;
          }

          const editIndex = edits.findIndex(
            (edit) => edit.start <= span.start && span.end <= edit.end && edit.end > edit.start,
          );

          if (editIndex === -1) {
            continue;
          }

          const enclosing = edits[editIndex];

          if (enclosing === undefined) {
            continue;
          }

          hunk.captured = true;
          captured.push({
            editIndex,
            hunk,
            length: span.end - span.start,
            offset: span.start - enclosing.start,
          });
        }
      }
    }

    return captured;
  }

  record(items: readonly HistoryItem[], coalesce = false): void {
    if (items.length === 0) {
      return;
    }

    this.redoStack = [];

    if (coalesce && this.open && items.length === 1) {
      const [incoming] = items;
      const top = this.undoStack.at(-1);
      const existing = top?.items.length === 1 ? top.items[0] : undefined;

      if (
        top !== undefined &&
        incoming?.kind === "fields" &&
        existing?.kind === "fields" &&
        incoming.id === existing.id &&
        sameKeyList(incoming.keys, existing.keys)
      ) {
        top.items[0] = { ...existing, after: incoming.after };

        return;
      }
    }

    this.undoStack.push({ items: [...items] });

    if (this.undoStack.length > MAX_STEPS) {
      this.undoStack.shift();
    }

    this.open = coalesce;
  }

  undo(checker: ((file: string, text: string) => string | null) | null): StepOutcome {
    const step = this.undoStack.pop();

    if (step === undefined) {
      return { changed: false, skipped: false };
    }

    this.open = false;

    return this.runStep(step, this.redoStack, checker);
  }

  redo(checker: ((file: string, text: string) => string | null) | null): StepOutcome {
    const step = this.redoStack.pop();

    if (step === undefined) {
      return { changed: false, skipped: false };
    }

    this.open = false;

    return this.runStep(step, this.undoStack, checker);
  }

  private runStep(
    step: HistoryStep,
    opposite: HistoryStep[],
    checker: ((file: string, text: string) => string | null) | null,
  ): StepOutcome {
    const inverse: HistoryItem[] = [];
    let skipped = false;

    this.doc.transact(() => {
      for (const item of step.items.toReversed()) {
        const next = this.invertItem(item, opposite, checker);

        if (next === null) {
          skipped = true;
        } else {
          inverse.push(next);
        }
      }
    }, this.origin);

    if (inverse.length > 0) {
      opposite.push({ items: inverse.toReversed() });

      if (opposite.length > MAX_STEPS) {
        opposite.shift();
      }
    }

    return { changed: inverse.length > 0, skipped };
  }

  private invertItem(
    item: HistoryItem,
    opposite: readonly HistoryStep[],
    checker: ((file: string, text: string) => string | null) | null,
  ): HistoryItem | null {
    switch (item.kind) {
      case "text": {
        return this.invertText(item, opposite, checker);
      }

      case "createFile": {
        const files = filesOf(this.doc);
        const ytext = files.get(item.file);

        if (ytext === undefined || ytext.toString() !== item.content) {
          return null;
        }

        const detached = this.detachFile(item.file);
        files.delete(item.file);

        return { content: item.content, detached, file: item.file, kind: "deleteFile" };
      }

      case "deleteFile": {
        const files = filesOf(this.doc);

        if (files.has(item.file)) {
          return null;
        }

        textOf(this.doc, item.file).insert(0, item.content);
        this.reattachFile(item.file, item.detached);

        return { content: item.content, file: item.file, kind: "createFile" };
      }

      case "fields": {
        const found = artboardEntryAt(this.doc, item.id);

        if (found === null || !fieldsMatch(found.entry, item.keys, item.after)) {
          return null;
        }

        writeFields(found.entry, item.keys, item.before);

        return {
          after: item.before,
          before: item.after,
          id: item.id,
          keys: item.keys,
          kind: "fields",
        };
      }

      case "addBoard": {
        return this.invertAddBoard(item);
      }

      case "removeBoard": {
        return this.invertRemoveBoard(item);
      }

      default: {
        const exhaustive: never = item;
        throw new Error(`unknown history item: ${JSON.stringify(exhaustive)}`);
      }
    }
  }

  private invertText(
    item: Extract<HistoryItem, { kind: "text" }>,
    opposite: readonly HistoryStep[],
    checker: ((file: string, text: string) => string | null) | null,
  ): HistoryItem | null {
    const ytext = filesOf(this.doc).get(item.file);

    if (ytext === undefined) {
      return null;
    }

    const current = ytext.toString();

    const resolved: { readonly end: number; readonly hunk: TextHunk; readonly start: number }[] =
      [];

    for (const hunk of item.hunks) {
      const span = resolveHunk(this.doc, ytext, current, hunk);

      if (span === null) {
        return null;
      }

      resolved.push({ end: span.end, hunk, start: span.start });
    }

    resolved.sort((a, b) => a.start - b.start || a.end - b.end);

    for (let index = 1; index < resolved.length; index += 1) {
      if ((resolved[index]?.start ?? 0) < (resolved[index - 1]?.end ?? 0)) {
        return null;
      }
    }

    const edits: TextEdit[] = resolved.map(({ end, hunk, start }) => ({
      end,
      file: item.file,
      insert: hunk.previous,
      start,
    }));

    // If the file compiles right now, refuse an undo that would stop it compiling.
    if (checker !== null && checker(item.file, current) === null) {
      let simulated = current;

      for (const edit of edits.toReversed()) {
        simulated = simulated.slice(0, edit.start) + edit.insert + simulated.slice(edit.end);
      }

      if (checker(item.file, simulated) !== null) {
        return null;
      }
    }

    const captured = this.captureNestedHunks(opposite, item.file, ytext, current, edits);

    applyTextEdits(this.doc, edits, this.origin);

    const after = ytext.toString();
    const inverseHunks: TextHunk[] = [];
    const restoredStarts: number[] = [];
    let delta = 0;

    for (const { end, hunk, start } of resolved) {
      const newStart = start + delta;
      restoredStarts.push(newStart);
      inverseHunks.push(makeHunk(ytext, after, newStart, hunk.written, hunk.previous));
      delta += hunk.previous.length - (end - start);
    }

    if (item.captured !== undefined) {
      for (const parked of item.captured) {
        const base = restoredStarts[parked.editIndex];

        if (base !== undefined) {
          anchorHunk(
            parked.hunk,
            ytext,
            base + parked.offset,
            base + parked.offset + parked.length,
          );
        }
      }
    }

    return captured.length > 0
      ? { captured, file: item.file, hunks: inverseHunks, kind: "text" }
      : { file: item.file, hunks: inverseHunks, kind: "text" };
  }

  private invertAddBoard(item: Extract<HistoryItem, { kind: "addBoard" }>): HistoryItem | null {
    const found = artboardEntryAt(this.doc, item.artboard.id);

    if (found === null || !boardMatches(found.entry, item.artboard)) {
      return null;
    }

    const files = filesOf(this.doc);

    if (item.file !== undefined) {
      const ytext = files.get(item.file.path);

      if (ytext === undefined || ytext.toString() !== item.file.content) {
        return null;
      }
    }

    const snap = snapshotBoard(this.doc, item.artboard.id);

    if (snap === null) {
      return null;
    }

    const canvas = this.doc.getMap<Y.Array<Y.Map<unknown>>>(CANVAS_MAP);
    artboardsList(this.doc).delete(found.index, 1);
    disconnect(canvas, item.artboard.id);

    let fileSnap: FileSnapshot | undefined;

    if (item.file !== undefined) {
      const detached = this.detachFile(item.file.path);
      files.delete(item.file.path);
      fileSnap = { content: item.file.content, detached, path: item.file.path };
    }

    return fileSnap === undefined
      ? {
          artboard: snap.artboard,
          connections: snap.connections,
          index: snap.index,
          kind: "removeBoard",
        }
      : {
          artboard: snap.artboard,
          connections: snap.connections,
          file: fileSnap,
          index: snap.index,
          kind: "removeBoard",
        };
  }

  private invertRemoveBoard(
    item: Extract<HistoryItem, { kind: "removeBoard" }>,
  ): HistoryItem | null {
    if (artboardEntryAt(this.doc, item.artboard.id) !== null) {
      return null;
    }

    const files = filesOf(this.doc);

    if (item.file !== undefined && files.has(item.file.path)) {
      return null;
    }

    if (item.file !== undefined) {
      textOf(this.doc, item.file.path).insert(0, item.file.content);
      this.reattachFile(item.file.path, item.file.detached);
    }

    const list = artboardsList(this.doc);
    const at = Math.min(item.index, list.length);
    list.insert(at, [makeBoardMap(item.artboard)]);

    const ids = new Set(readManifest(this.doc).artboards.map((entry) => entry.id));
    const links = connectionsList(this.doc);

    for (const link of item.connections) {
      if (ids.has(link.from) && ids.has(link.to)) {
        const map = new Y.Map<unknown>();
        map.set("id", link.id);
        map.set("from", link.from);
        map.set("to", link.to);
        map.set("transition", link.transition);
        links.push([map]);
      }
    }

    return item.file === undefined
      ? { artboard: item.artboard, kind: "addBoard" }
      : {
          artboard: item.artboard,
          file: { content: item.file.content, path: item.file.path },
          kind: "addBoard",
        };
  }
}
