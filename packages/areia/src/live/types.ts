/**
 * The contract between the canvas and the live project. Layout lives in
 * Yjs maps (see `doc.ts`), source files in Yjs texts; `studio.json` stays
 * the exported file format. Nothing here names a revision, a change id or
 * a refusal: updates are idempotent and commutative, so the wire carries
 * no ordering metadata at all.
 */

/** One artboard: an Ilha component with a size on the canvas. */
export interface Artboard {
  readonly id: string;
  readonly name: string;
  /** Project-relative path, default-exports an Ilha component. */
  readonly file: string;
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
  /** With an address it is a page. */
  readonly path?: string;
  /** With a length in milliseconds it is a video sequence. */
  readonly duration?: number;
}

export interface ArtboardConnection {
  readonly id: string;
  readonly from: string;
  readonly to: string;
  readonly transition: string;
}

/** `studio.json` at the project root: layout only, never design. */
export interface Manifest {
  readonly artboards: readonly Artboard[];
  readonly connections: readonly ArtboardConnection[];
}

/** One replacement of `[start, end)` with `insert`, UTF-16 offsets like `slice`. */
export interface TextEdit {
  readonly file: string;
  readonly start: number;
  readonly end: number;
  readonly insert: string;
}

/** What a connected client has selected. */
export type Selection = {
  readonly artboard: string;
  readonly element?: { readonly file: string; readonly offset: number };
} | null;
