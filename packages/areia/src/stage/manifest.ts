/* oxlint-disable anti-slop/no-runtime-typeof, anti-slop/no-unknown-parameters -- studio.json arrives as unknown JSON; narrowing it here IS the boundary parse, and Artboard/Connection are the domain values. */
/**
 * The canvas and the live project build against this contract and nothing
 * else. The layout lives in `studio.json` at the project root; never design.
 */

import type { ProjectFiles } from "../project.ts";

/** One artboard on the infinite canvas. */
export interface Artboard {
  readonly id: string;
  readonly name: string;
  /** Default-exports an Ilha component (or a composition; size wins). */
  readonly file: string;
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
  /** A page when set. */
  readonly path?: string;
  /** A sequence when set, in milliseconds. */
  readonly duration?: number;
}

export interface Connection {
  readonly id: string;
  readonly from: string;
  readonly to: string;
  readonly transition: string;
}

export interface Manifest {
  readonly artboards: readonly Artboard[];
  readonly connections: readonly Connection[];
}

/** A text edit against a known revision. Offsets are UTF-16 code units. */
export interface TextEdit {
  readonly file: string;
  readonly start: number;
  readonly end: number;
  readonly insert: string;
}

export interface Change {
  readonly id: string;
  readonly base: number;
  readonly author: string;
  readonly edits: readonly TextEdit[];
  readonly create?: Readonly<Record<string, string>>;
  readonly remove?: readonly string[];
}

export interface Applied {
  readonly revision: number;
  readonly change: Change;
}

/** A selected artboard, optionally with an element inside it. */
export type Selection = {
  readonly artboard: string;
  readonly element?: { readonly file: string; readonly offset: number };
} | null;

const isArtboard = (value: {
  id: unknown;
  name: unknown;
  file: unknown;
  x: unknown;
  y: unknown;
  width: unknown;
  height: unknown;
  path?: unknown;
  duration?: unknown;
}): value is Artboard =>
  typeof value.id === "string" &&
  typeof value.name === "string" &&
  typeof value.file === "string" &&
  typeof value.x === "number" &&
  typeof value.y === "number" &&
  typeof value.width === "number" &&
  typeof value.height === "number" &&
  Number.isFinite(value.x) &&
  Number.isFinite(value.y) &&
  Number.isFinite(value.width) &&
  Number.isFinite(value.height) &&
  value.width > 0 &&
  value.height > 0 &&
  (value.path === undefined || typeof value.path === "string") &&
  (value.duration === undefined ||
    value.duration === null ||
    (typeof value.duration === "number" && Number.isFinite(value.duration) && value.duration > 0));

/** Parse `studio.json` at the boundary. Throws what the caller reports. */
export const parseManifest = (raw: unknown): Manifest => {
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) {
    throw new Error("studio.json must be an object");
  }

  // SAFETY: the check above leaves a plain object; its two known keys are read as unknown and validated below.
  const { artboards, connections } = raw as {
    artboards?: unknown;
    connections?: unknown;
  };

  if (!Array.isArray(artboards)) {
    throw new TypeError("studio.json needs an artboards array");
  }

  const seen = new Set<string>();

  const boards: Artboard[] = artboards.map((entry) => {
    if (typeof entry !== "object" || entry === null) {
      throw new Error("every artboard must be an object");
    }

    // SAFETY: the check above leaves a plain object; every field is read as unknown and validated below.
    const board = entry as {
      id: unknown;
      name: unknown;
      file: unknown;
      x: unknown;
      y: unknown;
      width: unknown;
      height: unknown;
      path?: unknown;
      duration?: unknown;
    };

    if (!isArtboard(board)) {
      throw new Error(
        `artboard ${JSON.stringify(board.id)} needs an id, name, file, x, y and a positive width and height`,
      );
    }

    if (seen.has(board.id)) {
      throw new Error(`duplicate artboard id ${board.id}`);
    }

    seen.add(board.id);

    return board;
  });

  const links: Connection[] = [];

  if (connections !== undefined) {
    if (!Array.isArray(connections)) {
      throw new TypeError("connections must be an array");
    }

    for (const entry of connections) {
      if (typeof entry !== "object" || entry === null) {
        throw new TypeError("every connection must be an object");
      }

      // SAFETY: connections come from parsed JSON, so every value is plain data; a missing key reads undefined and fails the check below.
      const { from, id, to, transition } = entry as Record<string, string | undefined>;

      if (
        typeof id !== "string" ||
        typeof from !== "string" ||
        typeof to !== "string" ||
        typeof transition !== "string"
      ) {
        throw new TypeError("every connection needs an id, from, to and transition");
      }

      links.push({ from, id, to, transition });
    }
  }

  return { artboards: boards, connections: links };
};

/**
 * Apply a change's text edits to `files`. Edits run against the file text at
 * `change.base`; an edit outside its file, or one overlapping an earlier edit
 * of the same change, refuses the whole change with an Error. Pure.
 */
export const applyChange = (files: ProjectFiles, change: Change): ProjectFiles => {
  const next = new Map(files);

  for (const file of change.remove ?? []) {
    next.delete(file);
  }

  for (const [file, content] of Object.entries(change.create ?? {})) {
    next.set(file, content);
  }

  // Later edits shift offsets, so apply from the end of each file backwards.
  const byFile = new Map<string, TextEdit[]>();

  for (const edit of change.edits) {
    const list = byFile.get(edit.file) ?? [];
    list.push(edit);
    byFile.set(edit.file, list);
  }

  for (const [file, edits] of byFile) {
    const content = next.get(file);

    if (typeof content !== "string") {
      throw new TypeError(`change ${change.id} edits missing file ${file}`);
    }

    const ordered = [...edits].toSorted((a, b) => b.start - a.start);
    let text = content;
    let ceiling = text.length;

    for (const edit of ordered) {
      if (
        !Number.isInteger(edit.start) ||
        !Number.isInteger(edit.end) ||
        edit.start < 0 ||
        edit.end < edit.start ||
        edit.end > ceiling ||
        typeof edit.insert !== "string"
      ) {
        throw new Error(`change ${change.id} has an overlapping or out-of-range edit in ${file}`);
      }

      ceiling = edit.start;
      text = text.slice(0, edit.start) + edit.insert + text.slice(edit.end);
    }

    next.set(file, text);
  }

  return next;
};
