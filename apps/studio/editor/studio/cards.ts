/**
 * One record of atoms per artboard. The experiment in
 * `test/ilha-scope.test.ts` proves the rule this file implements: a parent
 * that reads a shared map and passes plain values re-renders every child,
 * while a child that reads its own atom re-renders alone. So the parent
 * subscribes only to the list of ids in view, and each card reads its own
 * record. Moving the view changes only the layer's transform and, when the
 * grid range changes, the list.
 *
 * Records are plain values plus the mounted card's handles. The card owns
 * its atoms (created in its own fiber, dropped with it) and seeds them from
 * the plain record; writers update the plain record and, when the card is
 * mounted, its atoms. An off-screen board keeps only its plain record, so a
 * picture landing for it touches no mounted card.
 */

import type { CompiledProject } from "areia/compiler";
import type { Artboard, FrameBox, FrameStyle } from "areia/stage";
import type { AtomHandle } from "ilha";

import type { Anchor } from "../selection.ts";
import type { EntryAssets } from "./store.ts";
import type { Edge, Gesture, Marks } from "./arrange.ts";
import type { FrameHost } from "./frames.ts";

/** One idle picture: a finished canvas, and the scale it was taken at. */
export interface CanvasShot {
  readonly canvas: HTMLCanvasElement;
  /** The artboard's size when it was taken. */
  readonly height: number;
  readonly rev: number;
  readonly scale: number;
  readonly width: number;
}

/** Text being edited in editor DOM over one board, and where it commits. */
export interface TextDraft {
  readonly box: FrameBox;
  readonly value: string;
  /** The text as the editor opened it: only what differs from it is written. */
  readonly base: string;
  /** The element being typed into, followed through other people's edits. */
  readonly at: Anchor;
  /** The node the frame hides meanwhile, and which copy of it. */
  readonly shows: Anchor;
  readonly copy: number;
  /** The element's computed style, for the overlay to wear. */
  readonly style: FrameStyle | null;
}

/** Plain per-board values: the source of truth seeds and unmounts read. */
export interface CardValue {
  artboard: Artboard;
  shot: CanvasShot | null;
  box: FrameBox | null;
  /** The element the layers list points at. */
  hover: FrameBox | null;
  /** What an arrange gesture draws. */
  marks: Marks | null;
  /** The selection is a tag, so it has a size to drag. */
  resizable: boolean;
  dead: string | null;
  retired: boolean;
  live: boolean;
  selected: boolean;
  hovered: boolean;
  /** Who else looks at this board: an author name, or null. */
  presence: string | null;
  time: number;
  text: TextDraft | null;
}

/** Per-board atoms, owned by the mounted card. */
export interface CardAtoms {
  readonly artboard: AtomHandle<Artboard>;
  readonly shot: AtomHandle<CanvasShot | null>;
  readonly box: AtomHandle<FrameBox | null>;
  readonly hover: AtomHandle<FrameBox | null>;
  readonly marks: AtomHandle<Marks | null>;
  readonly resizable: AtomHandle<boolean>;
  readonly dead: AtomHandle<string | null>;
  readonly retired: AtomHandle<boolean>;
  readonly live: AtomHandle<boolean>;
  readonly selected: AtomHandle<boolean>;
  readonly hovered: AtomHandle<boolean>;
  readonly presence: AtomHandle<string | null>;
  readonly time: AtomHandle<number>;
  readonly text: AtomHandle<TextDraft | null>;
}

/** Compiled output plus per-artboard assets, read at load time, never subscribed. */
export interface ProjectRef {
  current: {
    readonly assetsFor: (entry: string) => EntryAssets;
    readonly exportBlock: (entry: string) => string | null;
    readonly exportBlockAll: () => string | null;
    readonly compiled: CompiledProject | null;
  };
}

/** Stable callbacks the cards and canvas call; all read current state. */
export interface StudioActions {
  readonly setPan: (x: number, y: number) => void;
  readonly setZoom: (value: number) => void;
  readonly visible: (
    ids: readonly string[],
    viewport: { x: number; y: number; width: number; height: number },
  ) => void;
  readonly viewport: (viewport: { x: number; y: number; width: number; height: number }) => void;
  readonly select: (id: string | null) => void;
  readonly pick: (id: string, x: number, y: number) => void;
  readonly openText: (id: string, x: number, y: number) => void;
  /** Start dragging the selected element; null when it cannot move. */
  readonly grabElement: (id: string, event: PointerEvent, surface: DOMRect) => Gesture | null;
  /** Start resizing the selected element from one of its handles. */
  readonly grabHandle: (
    id: string,
    edge: Edge,
    event: PointerEvent,
    surface: DOMRect,
  ) => Gesture | null;
  readonly commitText: (id: string, value: string) => void;
  readonly cancelText: (id: string) => void;
  /** The draft's current text, synced on every keystroke: a deselect that
   * commits (like blur does) never reaches for the unmounted DOM. */
  readonly editDraft: (id: string, value: string) => void;
  readonly move: (id: string, x: number, y: number) => void;
  readonly resize: (id: string, width: number, height: number) => void;
  readonly beginDrag: () => void;
  readonly endDrag: () => void;
  readonly retry: (id: string) => void;
  readonly host: (id: string, host: FrameHost | null) => void;
  readonly hover: (id: string | null) => void;
  /** Files from the computer land on the artboard. */
  readonly dropFiles: (id: string, files: readonly File[]) => void;
  readonly fail: (id: string, message: string) => void;
  readonly retire: (id: string) => void;
  readonly undo: () => boolean;
  readonly redo: () => boolean;
  readonly undoAgent: () => boolean;
  readonly seedOf: (id: string) => CardValue;
  readonly mount: (id: string, handles: CardAtoms) => void;
  readonly unmount: (id: string) => void;
  readonly noteRender: (id: string) => void;
}

export interface CardStore {
  /** Plain values for every known board. */
  readonly values: Map<string, CardValue>;
  /** Handles of mounted cards, for targeted writes. */
  readonly mounted: Map<string, CardAtoms>;
  /** Render counts per board, for the proof probes. */
  readonly renders: Map<string, number>;
  canvasRenders: number;
}

export const createCardStore = (): CardStore => ({
  canvasRenders: 0,
  mounted: new Map(),
  renders: new Map(),
  values: new Map(),
});

const emptyValue = (artboard: Artboard): CardValue => ({
  artboard,
  box: null,
  dead: null,
  hover: null,
  hovered: false,
  live: false,
  marks: null,
  presence: null,
  resizable: false,
  retired: false,
  selected: false,
  shot: null,
  text: null,
  time: 0,
});

const sameBoard = (a: Artboard, b: Artboard): boolean =>
  a.id === b.id &&
  a.name === b.name &&
  a.file === b.file &&
  a.x === b.x &&
  a.y === b.y &&
  a.width === b.width &&
  a.height === b.height &&
  a.path === b.path &&
  a.duration === b.duration;

/** Create the record for a new board, or refresh a moved one's geometry. */
const syncCard = (store: CardStore, board: Artboard): void => {
  const value = store.values.get(board.id);

  if (!value) {
    store.values.set(board.id, emptyValue(board));

    return;
  }

  if (!sameBoard(value.artboard, board)) {
    value.artboard = board;
    store.mounted.get(board.id)?.artboard.set(board);
  }
};

export interface Synced {
  readonly created: boolean;
  /** The selected board is gone. */
  readonly lost: boolean;
}

/** Bring the records in line with the canvas: new boards get one, removed ones lose theirs. */
export const syncCards = (
  store: CardStore,
  artboards: readonly Artboard[],
  selected: string | null,
): Synced => {
  let created = false;
  let lost = false;

  for (const board of artboards) {
    if (!store.values.has(board.id)) {
      created = true;
    }

    syncCard(store, board);
  }

  if (store.values.size !== artboards.length) {
    const ids = new Set(artboards.map((board) => board.id));

    for (const id of store.values.keys()) {
      if (!ids.has(id)) {
        // Its card unmounts on its own.
        store.values.delete(id);
        lost ||= id === selected;
      }
    }
  }

  return { created, lost } satisfies Synced;
};

/** Write plain values and mirror them into the mounted card's atoms. */
export const writeCard = (store: CardStore, id: string, patch: Partial<CardValue>): void => {
  const value = store.values.get(id);

  if (!value) {
    return;
  }

  const handles = store.mounted.get(id);

  // SAFETY: patch is a Partial of this exact record, so its keys are record keys.
  for (const key of Object.keys(patch) as (keyof CardValue)[]) {
    const next = patch[key];

    if (next !== undefined && !Object.is(value[key], next)) {
      assign(value, key, next);
      setHandle(handles, key, next);
    }
  }
};

const assign = <K extends keyof CardValue>(value: CardValue, key: K, next: CardValue[K]): void => {
  value[key] = next;
};

/** One mirrored set; the cast pairs each key with its own handle type. */
const setHandle = <K extends keyof CardValue>(
  handles: CardAtoms | undefined,
  key: K,
  next: CardValue[K],
): void => {
  // SAFETY: each CardAtoms field is the AtomHandle of the matching CardValue field.
  const handle = handles?.[key] as AtomHandle<CardValue[K]> | undefined;
  handle?.set(next);
};
