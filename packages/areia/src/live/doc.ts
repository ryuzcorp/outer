/**
 * The shared live document: one `Y.Doc` per project, framework-free and
 * with no parser, so the browser client, the proof page and the server all
 * build against it without dragging a parser into their bundles.
 *
 * Layout:
 * - `files`: a `Y.Map` from path to `Y.Text`, one entry per source file.
 * - `canvas`: a `Y.Map` holding `artboards` and `connections` as
 *   `Y.Array`s of `Y.Map`s. Moving two artboards at once is one
 *   transaction over two maps, so concurrent moves never conflict the way
 *   two JSON-text replacements of `studio.json` did.
 *
 * `studio.json` stays the exported file format: `exportStudioJson` prints
 * it from the canvas maps, `importManifest` fills them. The document never
 * stores a `studio.json` text file.
 */
import * as Y from "yjs";

import { parseManifest, printManifest } from "./manifest.ts";
import { MAX_COORD, checkId, checkName, checkPagePath, checkProjectPath } from "./paths.ts";
import type { Artboard, ArtboardConnection, Manifest, TextEdit } from "./types.ts";

/** `Y.Map` name holding path to `Y.Text` for every source file. */
export const FILES_MAP = "files";

/** `Y.Map` name holding the canvas `Y.Array`s. */
export const CANVAS_MAP = "canvas";

/** Canvas key for the artboard array. */
export const ARTBOARDS_KEY = "artboards";

/** Canvas key for the connection array. */
export const CONNECTIONS_KEY = "connections";

/** Origin of transactions the local person made. */
export const LOCAL_ORIGIN = "local";

/** Origin of transactions the agent made through MCP. */
export const AGENT_ORIGIN = "agent";

/** The files map, created on first use. */
export const filesOf = (doc: Y.Doc): Y.Map<Y.Text> => doc.getMap(FILES_MAP);

/**
 * True when the document holds no files and no canvas entries. Reading
 * never creates the roots: a creating read would plant empty arrays that
 * later fight the seed's own arrays for the same canvas keys, and the
 * winner would be random per provision.
 */
export const isEmptyDoc = (doc: Y.Doc): boolean => {
  const files = doc.share.get(FILES_MAP);

  if (files instanceof Y.Map && files.size > 0) {
    return false;
  }

  const canvas = doc.share.get(CANVAS_MAP);

  if (!(canvas instanceof Y.Map)) {
    return true;
  }

  const artboards = canvas.get(ARTBOARDS_KEY);
  const connections = canvas.get(CONNECTIONS_KEY);

  return (
    !(artboards instanceof Y.Array && artboards.length > 0) &&
    !(connections instanceof Y.Array && connections.length > 0)
  );
};

/** The text of one file, created empty on first use. */
export const textOf = (doc: Y.Doc, path: string): Y.Text => {
  const files = filesOf(doc);
  const have = files.get(path);

  if (have !== undefined) {
    return have;
  }

  const fresh = new Y.Text();
  files.set(path, fresh);

  return fresh;
};

/** Read every source file out of the document. */
export const readFiles = (doc: Y.Doc) =>
  Object.fromEntries([...filesOf(doc)].map(([path, text]) => [path, text.toString()]));

/** What a Yjs transaction origin carries in this project. */
export type TransactionOrigin = string | Y.UndoManager | null;

/** Read one file, or null when it is not in the document. */
export const readText = (doc: Y.Doc, path: string): string | null =>
  filesOf(doc).get(path)?.toString() ?? null;

/** The canvas map, created on first use. */
const canvasOf = (doc: Y.Doc): Y.Map<Y.Array<Y.Map<unknown>>> => doc.getMap(CANVAS_MAP);

/** The artboard array, created empty on first use. */
const artboardsOf = (doc: Y.Doc): Y.Array<Y.Map<unknown>> => {
  const canvas = canvasOf(doc);
  const have = canvas.get(ARTBOARDS_KEY);

  if (have !== undefined) {
    return have;
  }

  const fresh = new Y.Array<Y.Map<unknown>>();
  canvas.set(ARTBOARDS_KEY, fresh);

  return fresh;
};

/** The connection array, created empty on first use. */
const connectionsOf = (doc: Y.Doc): Y.Array<Y.Map<unknown>> => {
  const canvas = canvasOf(doc);
  const have = canvas.get(CONNECTIONS_KEY);

  if (have !== undefined) {
    return have;
  }

  const fresh = new Y.Array<Y.Map<unknown>>();
  canvas.set(CONNECTIONS_KEY, fresh);

  return fresh;
};

const artboardToMap = (artboard: Artboard): Y.Map<unknown> => {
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

/**
 * Replace the canvas with a manifest: one transaction, so a concurrent
 * move merges field by field instead of conflicting on JSON text.
 */
export const importManifest = (
  doc: Y.Doc,
  manifest: Manifest,
  origin: TransactionOrigin = null,
): void => {
  doc.transact(() => {
    const artboards = artboardsOf(doc);
    artboards.delete(0, artboards.length);

    for (const artboard of manifest.artboards) {
      artboards.push([artboardToMap(artboard)]);
    }

    const connections = connectionsOf(doc);
    connections.delete(0, connections.length);

    for (const link of manifest.connections) {
      const map = new Y.Map<unknown>();
      map.set("id", link.id);
      map.set("from", link.from);
      map.set("to", link.to);
      map.set("transition", link.transition);
      connections.push([map]);
    }
  }, origin);
};

/** Read the canvas back out, validated the same way `studio.json` is. */
export const readManifest = (doc: Y.Doc): Manifest => parseManifest(exportStudioJson(doc));

/** Print the canvas as `studio.json`. */
export const exportStudioJson = (doc: Y.Doc): string => {
  const canvas = canvasOf(doc);
  const artboards = canvas.get(ARTBOARDS_KEY);
  const connections = canvas.get(CONNECTIONS_KEY);

  // SAFETY: toJSON of an array of string-keyed primitive maps is plain
  // JSON; readManifest parses it right back through the manifest schema.
  const artboardsJson = (artboards instanceof Y.Array ? artboards.toJSON() : []) as Artboard[];

  // SAFETY: toJSON of an array of string-keyed primitive maps is plain
  // JSON; readManifest parses it right back through the manifest schema.
  const connectionsJson = (
    connections instanceof Y.Array ? connections.toJSON() : []
  ) as ArtboardConnection[];

  return printManifest({
    artboards: artboardsJson,
    connections: connectionsJson,
  });
};

/** One canvas mutation: add, move, resize, rename, set or remove an artboard. */
export type CanvasOp =
  | {
      readonly op: "add";
      readonly id: string;
      readonly file: string;
      readonly name?: string;
      readonly x?: number;
      readonly y?: number;
      readonly width: number;
      readonly height: number;
      readonly path?: string;
      readonly duration?: number;
    }
  | {
      readonly op: "move";
      readonly id: string;
      readonly x: number;
      readonly y: number;
    }
  | {
      readonly op: "resize";
      readonly id: string;
      readonly width: number;
      readonly height: number;
    }
  | { readonly op: "rename"; readonly id: string; readonly name: string }
  /**
   * The page address or video length; null clears it. A page has no length
   * and a video no address, so setting one clears the other.
   */
  | {
      readonly op: "set";
      readonly id: string;
      readonly path?: string | null;
      readonly duration?: number | null;
    }
  | { readonly op: "remove"; readonly id: string };

/**
 * Apply exact-offset edits against the current document. Callers address
 * the text they see, and the view is the document, so offsets are always
 * current: no base, no rebase. Groups share one transaction per file.
 */
export const applyTextEdits = (
  doc: Y.Doc,
  edits: readonly TextEdit[],
  origin: TransactionOrigin = null,
): void => {
  const grouped = new Map<string, TextEdit[]>();

  for (const edit of edits) {
    grouped.set(edit.file, [...(grouped.get(edit.file) ?? []), edit]);
  }

  doc.transact(() => {
    for (const [file, fileEdits] of grouped) {
      const text = textOf(doc, file);
      // Descending so earlier offsets in this list stay valid.
      const ordered = fileEdits.toSorted((a, b) => b.start - a.start);

      for (const edit of ordered) {
        text.delete(edit.start, edit.end - edit.start);
        text.insert(edit.start, edit.insert);
      }
    }
  }, origin);
};

/**
 * The smallest single change turning `before` into `after`: the common
 * prefix stays, the common suffix stays, the middle is replaced. MCP agent
 * edits apply through this, so a person's caret and nearby typing survive
 * as the smallest possible disruption.
 */
export const diffToEdit = (file: string, before: string, after: string): TextEdit | null => {
  if (before === after) {
    return null;
  }

  let start = 0;

  while (start < before.length && start < after.length && before[start] === after[start]) {
    start += 1;
  }

  let endBefore = before.length;
  let endAfter = after.length;

  while (endBefore > start && endAfter > start && before[endBefore - 1] === after[endAfter - 1]) {
    endBefore -= 1;
    endAfter -= 1;
  }

  return {
    end: endBefore,
    file,
    insert: after.slice(start, endAfter),
    start,
  };
};

/** Tag openers and closers apart, so a diff can keep an element's `<`. */
const TOKEN = /<\/|<|>|\n|[^\S\n]+|[^<>\s]+/gu;

/** A token this common anchors nothing: matching on it only guesses. */
const MAX_REPEATS = 64;

interface Run {
  readonly a: number;
  readonly b: number;
  readonly length: number;
}

/**
 * The longest run shared by both ranges around one of the rarest tokens they
 * share (the histogram diff), so a unique word holds the tags around it.
 */
const anchorRun = (
  a: readonly string[],
  b: readonly string[],
  [a0, a1, b0, b1]: readonly [number, number, number, number],
): Run | null => {
  const seen = new Map<string, number[]>();

  for (let i = a0; i < a1; i += 1) {
    const token = a[i] ?? "";
    const at = seen.get(token);

    if (at === undefined) {
      seen.set(token, [i]);
    } else {
      at.push(i);
    }
  }

  let best: Run | null = null;
  let rarest = MAX_REPEATS + 1;

  for (let j = b0; j < b1; j += 1) {
    const at = seen.get(b[j] ?? "");

    if (at === undefined || at.length > rarest) {
      continue;
    }

    let next = j + 1;

    for (const i of at) {
      let before = 0;

      while (i - before > a0 && j - before > b0 && a[i - before - 1] === b[j - before - 1]) {
        before += 1;
      }

      let after = 1;

      while (i + after < a1 && j + after < b1 && a[i + after] === b[j + after]) {
        after += 1;
      }

      const length = before + after;

      if (at.length < rarest || length > (best?.length ?? 0)) {
        best = { a: i - before, b: j - before, length };
        rarest = at.length;
        next = j + after;
      }
    }

    j = next - 1;
  }

  return best;
};

/** The runs two token lists share, in order. */
const sharedRuns = (a: readonly string[], b: readonly string[]): Run[] => {
  const runs: Run[] = [];
  const todo: [number, number, number, number][] = [[0, a.length, 0, b.length]];

  for (let range = todo.pop(); range !== undefined; range = todo.pop()) {
    let [a0, a1, b0, b1] = range;
    let head = 0;

    while (a0 + head < a1 && b0 + head < b1 && a[a0 + head] === b[b0 + head]) {
      head += 1;
    }

    if (head > 0) {
      runs.push({ a: a0, b: b0, length: head });
      a0 += head;
      b0 += head;
    }

    let tail = 0;

    while (a1 - tail > a0 && b1 - tail > b0 && a[a1 - tail - 1] === b[b1 - tail - 1]) {
      tail += 1;
    }

    if (tail > 0) {
      a1 -= tail;
      b1 -= tail;
      runs.push({ a: a1, b: b1, length: tail });
    }

    const run = a0 < a1 && b0 < b1 ? anchorRun(a, b, [a0, a1, b0, b1]) : null;

    if (run) {
      runs.push(run);
      todo.push([a0, run.a, b0, run.b], [run.a + run.length, a1, run.b + run.length, b1]);
    }
  }

  return runs.toSorted((x, y) => x.a - y.a || x.b - y.b);
};

/** How much `tokens[from, to)` reads as whole elements: 2 best, 0 not at all. */
const wholeness = (tokens: readonly string[], from: number, to: number): number => {
  if (tokens[from] !== "<") {
    return 0;
  }

  let depth = 0;

  for (let i = from; i < to; i += 1) {
    if (tokens[i] === "<") {
      depth += 1;
    } else if (tokens[i] === "</") {
      depth -= 1;
    } else if (tokens[i] === ">" && (tokens[i - 1] ?? "").endsWith("/")) {
      depth -= 1;
    }

    if (depth < 0) {
      return 1;
    }
  }

  return depth === 0 ? 2 : 1;
};

/**
 * A pure insertion or deletion can often sit at several places with the same
 * result. Take the one that is a whole element, so the element next to it
 * keeps its own characters. `low` and `high` bound the slide.
 */
const slide = (
  tokens: readonly string[],
  from: number,
  to: number,
  [low, high]: readonly [number, number],
): number => {
  let first = 0;

  while (from + first - 1 >= low && tokens[from + first - 1] === tokens[to + first - 1]) {
    first -= 1;
  }

  let best = 0;
  let score = wholeness(tokens, from, to);

  for (let shift = first; to + shift <= high; shift += 1) {
    const at = wholeness(tokens, from + shift, to + shift);

    if (at > score) {
      best = shift;
      score = at;
    }

    if (tokens[from + shift] !== tokens[to + shift]) {
      break;
    }
  }

  return best;
};

/** One side of a diff: its tokens and where each starts in the text. */
interface Tokens {
  readonly text: string;
  readonly list: readonly string[];
  readonly at: readonly number[];
}

const tokensOf = (text: string): Tokens => {
  const list = text.match(TOKEN) ?? [];
  const at = [0];

  for (const token of list) {
    at.push((at.at(-1) ?? 0) + token.length);
  }

  return { at, list, text };
};

/**
 * The edit for one gap between shared runs. A pure insertion or deletion
 * stays on the slid token boundaries; a replacement is trimmed further.
 */
const gapEdit = (
  file: string,
  [a, b]: readonly [Tokens, Tokens],
  [fromA, toA, fromB, toB]: readonly [number, number, number, number],
): TextEdit | null => {
  const insert = b.text.slice(b.at[fromB] ?? 0, b.at[toB] ?? 0);
  const start = a.at[fromA] ?? 0;
  const end = a.at[toA] ?? 0;

  if (fromA === toA || fromB === toB) {
    return { end, file, insert, start };
  }

  const edit = diffToEdit(file, a.text.slice(start, end), insert);

  return edit && { ...edit, end: start + edit.end, start: start + edit.start };
};

/**
 * The changes turning `before` into `after`, each as small as it can be.
 * Whatever a change does not touch keeps its identity in the document, so
 * another person's selection and caret stay on their element even when the
 * edit is far apart in the file, like an attribute and the style it names.
 */
export const diffToEdits = (file: string, before: string, after: string): TextEdit[] => {
  const a = tokensOf(before);
  const b = tokensOf(after);

  const runs = [...sharedRuns(a.list, b.list), { a: a.list.length, b: b.list.length, length: 0 }];

  const edits: TextEdit[] = [];
  let doneA = 0;
  let doneB = 0;
  let shared = 0;

  for (const run of runs) {
    if (run.a > doneA || run.b > doneB) {
      let shift = 0;

      // The slide may run through the shared tokens on either side.
      if (run.a === doneA) {
        shift = slide(b.list, doneB, run.b, [doneB - shared, run.b + run.length]);
      } else if (run.b === doneB) {
        shift = slide(a.list, doneA, run.a, [doneA - shared, run.a + run.length]);
      }

      const edit = gapEdit(
        file,
        [a, b],
        [doneA + shift, run.a + shift, doneB + shift, run.b + shift],
      );

      if (edit) {
        edits.push(edit);
      }
    }

    doneA = Math.max(doneA, run.a + run.length);
    doneB = Math.max(doneB, run.b + run.length);
    shared = run.length;
  }

  return edits;
};

// btoa and atob are globals on every runtime this module ships to: Node,
// Bun, browsers and workers alike. No Buffer fallback, no feature check.
const bytesToBase64 = (bytes: Uint8Array): string => {
  let text = "";

  for (const byte of bytes) {
    text += String.fromCodePoint(byte);
  }

  return btoa(text);
};

const base64ToBytes = (code: string): Uint8Array => {
  const text = atob(code);
  const bytes = new Uint8Array(text.length);

  for (const [index, char] of [...text].entries()) {
    bytes[index] = (char.codePointAt(0) ?? 0) % 256;
  }

  return bytes;
};

/** A Yjs update or state vector as a JSON-safe string. */
export const encodeUpdate = (update: Uint8Array): string => bytesToBase64(update);

/** Parse a coded update; throws on anything that is not base64 bytes. */
export const decodeUpdate = (code: string): Uint8Array => {
  if (code.length === 0 || !/^[A-Za-z0-9+/]*={0,2}$/u.test(code)) {
    throw new Error("update is not a base64 string");
  }

  return base64ToBytes(code);
};

/** The whole document as one coded update (a new client starts from this). */
export const encodeState = (doc: Y.Doc): string => encodeUpdate(Y.encodeStateAsUpdate(doc));

/** The update a peer holding `vector` still misses. */
export const encodeDiff = (doc: Y.Doc, vector: Uint8Array): string =>
  encodeUpdate(Y.encodeStateAsUpdate(doc, vector));

/** Parse a coded state vector; throws on anything malformed. */
export const decodeVector = (code: string): Uint8Array => decodeUpdate(code);

/**
 * Encode the caret as a relative position: it resolves against the
 * receiver's document, so it stays in the right place while others edit.
 * Null when the file or offset is out of range.
 */
export const encodeCaret = (doc: Y.Doc, file: string, offset: number): string | null => {
  const text = filesOf(doc).get(file);

  if (text === undefined || offset < 0 || offset > text.length) {
    return null;
  }

  try {
    const relative = Y.createRelativePositionFromTypeIndex(text, offset);

    return encodeUpdate(Y.encodeRelativePosition(relative));
  } catch {
    return null;
  }
};

/**
 * Resolve a coded caret in this document. Falls back to `fallback` when
 * the file is gone or the position no longer resolves.
 */
export const decodeCaret = (doc: Y.Doc, file: string, code: string, fallback: number): number => {
  try {
    const text = filesOf(doc).get(file);

    if (text === undefined) {
      return fallback;
    }

    const relative = Y.decodeRelativePosition(decodeUpdate(code));

    const absolute = Y.createAbsolutePositionFromRelativePosition(relative, doc);

    if (absolute === null || absolute.type !== text) {
      return fallback;
    }

    return absolute.index;
  } catch {
    return fallback;
  }
};

/**
 * Which artboards read any of `files`: shared sources pull every board
 * that roots at another file along. The pump uses this so one file's edit
 * only reloads or reshoots the boards that depend on it.
 */
export const artboardsForFiles = (manifest: Manifest, files: readonly string[]): string[] => {
  const names = new Set(files);
  const boards = manifest.artboards;
  const shared = [...names].some((file) => !boards.some((board) => board.file === file));

  return boards.filter((board) => shared || names.has(board.file)).map((board) => board.id);
};

const checkOpCoords = (
  kind: string,
  fields: readonly (readonly [string, number])[],
): string | null => {
  for (const [key, value] of fields) {
    if (!Number.isFinite(value)) {
      return `canvas ${kind} needs ${key} as a number`;
    }

    if (Math.abs(value) > MAX_COORD) {
      return `canvas ${kind} needs ${key} within ±${String(MAX_COORD)}`;
    }
  }

  return null;
};

const checkOpSize = (kind: string, width: number, height: number): string | null => {
  if (!Number.isFinite(width) || !Number.isFinite(height) || width <= 0 || height <= 0) {
    return `canvas ${kind} needs width and height above zero`;
  }

  return null;
};

const checkAddOp = (op: Extract<CanvasOp, { op: "add" }>): string | null => {
  const idProblem = checkId(op.id);

  if (idProblem !== null) {
    return `canvas add ${idProblem}`;
  }

  const nameProblem = checkName(op.name ?? op.id);

  if (nameProblem !== null) {
    return `canvas add ${nameProblem}`;
  }

  const fileProblem = checkProjectPath(op.file);

  if (fileProblem !== null) {
    return `canvas add ${fileProblem}`;
  }

  const geometry = checkOpCoords("add", [
    ["x", op.x ?? 0],
    ["y", op.y ?? 0],
    ["width", op.width],
    ["height", op.height],
  ]);

  if (geometry !== null) {
    return geometry;
  }

  const size = checkOpSize("add", op.width, op.height);

  if (size !== null) {
    return size;
  }

  if (op.path !== undefined) {
    const pathProblem = checkPagePath(op.path);

    if (pathProblem !== null) {
      return `canvas add ${pathProblem}`;
    }
  }

  if (op.duration !== undefined && (!Number.isFinite(op.duration) || op.duration <= 0)) {
    return "canvas add needs duration as a positive number of milliseconds";
  }

  return null;
};

/** Why a `set` op's values are not allowed, or null when they are. */
export const checkSetOp = ({ duration, path }: Extract<CanvasOp, { op: "set" }>): string | null => {
  if (path === undefined && duration === undefined) {
    return "canvas set needs a path or a duration";
  }

  if (path !== undefined && path !== null) {
    if (duration !== undefined && duration !== null) {
      return "canvas set takes a path or a duration, not both";
    }

    const problem = checkPagePath(path);

    return problem === null ? null : `canvas set ${problem}`;
  }

  if (duration !== undefined && duration !== null && !(Number.isFinite(duration) && duration > 0)) {
    return "canvas set needs duration as a positive number of milliseconds";
  }

  return null;
};

/** Write a checked `set` op into its artboard. */
export const setArtboard = (
  entry: Y.Map<unknown>,
  { duration, path }: Extract<CanvasOp, { op: "set" }>,
): void => {
  if (path === null) {
    entry.delete("path");
  } else if (path !== undefined) {
    entry.set("path", path);
    entry.delete("duration");
  }

  if (duration === null) {
    entry.delete("duration");
  } else if (duration !== undefined) {
    entry.set("duration", duration);
    entry.delete("path");
  }
};

/** A removed artboard takes its connections along: they would dangle. */
export const disconnect = (canvas: Y.Map<Y.Array<Y.Map<unknown>>>, id: string): void => {
  const connections = canvas.get(CONNECTIONS_KEY);

  for (let at = (connections?.length ?? 0) - 1; at >= 0; at -= 1) {
    const link = connections?.get(at);

    if (link?.get("from") === id || link?.get("to") === id) {
      connections?.delete(at, 1);
    }
  }
};

const checkOneOp = (op: CanvasOp): string | null => {
  switch (op.op) {
    case "add": {
      return checkAddOp(op);
    }

    case "move": {
      return checkOpCoords("move", [
        ["x", op.x],
        ["y", op.y],
      ]);
    }

    case "resize": {
      return (
        checkOpCoords("resize", [
          ["width", op.width],
          ["height", op.height],
        ]) ?? checkOpSize("resize", op.width, op.height)
      );
    }

    case "rename": {
      const problem = checkName(op.name);

      return problem === null ? null : `canvas rename ${problem}`;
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
};

/**
 * Validate every op against the manifest's rules, then apply the batch in
 * one transaction so concurrent moves merge field by field. Returns the
 * reason when the batch is refused, before anything is applied; null when
 * it landed. Editors send moves and resizes through this; the room
 * validates agent calls through its own stricter gate first.
 */
export const applyCanvasOps = (
  doc: Y.Doc,
  ops: readonly CanvasOp[],
  origin: TransactionOrigin = null,
): string | null => {
  const canvas = canvasOf(doc);
  let artboards = canvas.get(ARTBOARDS_KEY);

  if (artboards === undefined) {
    artboards = new Y.Array<Y.Map<unknown>>();
    canvas.set(ARTBOARDS_KEY, artboards);
  }

  const ids = new Set(artboards.toArray().map((entry) => entry.get("id")));

  for (const op of ops) {
    const values = checkOneOp(op);

    if (values !== null) {
      return values;
    }

    if (op.op === "add") {
      if (ids.has(op.id)) {
        return `artboard ${op.id} is already on the canvas`;
      }

      ids.add(op.id);
    } else {
      if (!ids.has(op.id)) {
        return `no artboard ${op.id} on the canvas`;
      }

      if (op.op === "remove") {
        ids.delete(op.id);
      }
    }
  }

  doc.transact(() => {
    for (const op of ops) {
      if (op.op === "add") {
        artboards.push([
          artboardToMap({
            duration: op.duration,
            file: op.file,
            height: op.height,
            id: op.id,
            name: op.name ?? op.id,
            path: op.path,
            width: op.width,
            x: op.x ?? 0,
            y: op.y ?? 0,
          }),
        ]);
      } else if (op.op === "remove") {
        const at = artboards.toArray().findIndex((entry) => entry.get("id") === op.id);
        artboards.delete(at, 1);
        disconnect(canvas, op.id);
      } else {
        const entry = artboards.toArray().find((candidate) => candidate.get("id") === op.id);

        if (op.op === "move") {
          entry?.set("x", op.x);
          entry?.set("y", op.y);
        } else if (op.op === "resize") {
          entry?.set("width", op.width);
          entry?.set("height", op.height);
        } else if (op.op === "rename") {
          entry?.set("name", op.name);
        } else if (entry) {
          setArtboard(entry, op);
        }
      }
    }
  }, origin);

  try {
    parseManifest(exportStudioJson(doc));
  } catch (error) {
    return error instanceof Error ? error.message : "the canvas is broken";
  }

  return null;
};

/**
 * Equality for tests: files plus the canvas export, with file keys sorted.
 * Restore replays the state encoding, which orders structs by client and
 * clock rather than insertion, so key order is not content.
 */
export const docFingerprint = (doc: Y.Doc): string =>
  JSON.stringify({
    canvas: exportStudioJson(doc),
    files: Object.fromEntries(
      Object.entries(readFiles(doc)).toSorted(([a], [b]) => (a < b ? -1 : 1)),
    ),
  });
