/**
 * The world grid the canvas virtualizes over. A `Virtualizer` lays items
 * out on one axis, so the canvas runs one per axis over uniform cells and
 * maps the visible cells back to artboards here. Pure: the canvas and the
 * tests share it, and updates touch only the artboards that changed.
 */

import type { Artboard } from "areia/stage";

/** World units per cell side. About one artboard: boards run 390–1920 wide. */
export const CELL = 1024;

export interface Bounds {
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
}

export interface Grid {
  /** Minimum of all artboard bounds: cells start here, so negatives work. */
  readonly originX: number;
  readonly originY: number;
  readonly cols: number;
  readonly rows: number;
  /** `"col,row"` to artboard ids in first-seen order. */
  readonly cells: ReadonlyMap<string, readonly string[]>;
}

const keyOf = (col: number, row: number): string => `${String(col)},${String(row)}`;

/** Columns and rows one artboard touches. */
export interface CellSpan {
  readonly minCol: number;
  readonly maxCol: number;
  readonly minRow: number;
  readonly maxRow: number;
}

/** An artboard ending exactly on a boundary claims the next cell too:
 * over-claiming keeps a board visible instead of dropping its edge cell. */
export const cellsFor = (board: Bounds, originX: number, originY: number): CellSpan => {
  const minCol = Math.floor((board.x - originX) / CELL);

  const maxCol = Math.max(minCol, Math.floor((board.x + board.width - originX) / CELL));

  const minRow = Math.floor((board.y - originY) / CELL);

  const maxRow = Math.max(minRow, Math.floor((board.y + board.height - originY) / CELL));

  return { maxCol, maxRow, minCol, minRow };
};

interface BoundsExtent {
  readonly originX: number;
  readonly originY: number;
  readonly maxX: number;
  readonly maxY: number;
}

const boundsOf = (artboards: readonly Artboard[]): BoundsExtent => {
  let originX = Infinity;
  let originY = Infinity;
  let maxX = -Infinity;
  let maxY = -Infinity;

  for (const board of artboards) {
    originX = Math.min(originX, board.x);
    originY = Math.min(originY, board.y);
    maxX = Math.max(maxX, board.x + board.width);
    maxY = Math.max(maxY, board.y + board.height);
  }

  if (artboards.length === 0) {
    originX = 0;
    originY = 0;
    maxX = 0;
    maxY = 0;
  }

  return { maxX, maxY, originX, originY };
};

/** Incremental grid state. `updateGrid` patches only artboards whose bounds
 * changed (move, resize, add, remove); an origin move rebuilds, which only
 * happens when a board crosses the old edge. */
export interface GridState {
  readonly grid: Grid;
  readonly bounds: ReadonlyMap<string, Bounds>;
}

export const emptyGridState = (): GridState => ({
  bounds: new Map(),
  grid: { cells: new Map(), cols: 0, originX: 0, originY: 0, rows: 0 },
});

/** Every cell key in a span. */
const keysFor = (span: CellSpan): string[] => {
  const keys: string[] = [];

  for (let col = span.minCol; col <= span.maxCol; col += 1) {
    for (let row = span.minRow; row <= span.maxRow; row += 1) {
      keys.push(keyOf(col, row));
    }
  }

  return keys;
};

const insertInto = (
  cells: Map<string, string[]>,
  board: Bounds,
  id: string,
  originX: number,
  originY: number,
): CellSpan => {
  const span = cellsFor(board, originX, originY);

  for (const key of keysFor(span)) {
    const ids = cells.get(key);

    if (ids) {
      if (!ids.includes(id)) {
        ids.push(id);
      }
    } else {
      cells.set(key, [id]);
    }
  }

  return span;
};

const removeFrom = (
  cells: Map<string, string[]>,
  board: Bounds,
  id: string,
  originX: number,
  originY: number,
): void => {
  for (const key of keysFor(cellsFor(board, originX, originY))) {
    const ids = cells.get(key);

    if (ids) {
      const next = ids.filter((entry) => entry !== id);

      if (next.length === 0) {
        cells.delete(key);
      } else {
        cells.set(key, next);
      }
    }
  }
};

const sameBounds = (a: Bounds, b: Bounds): boolean =>
  a.x === b.x && a.y === b.y && a.width === b.width && a.height === b.height;

export const updateGrid = (prev: GridState, artboards: readonly Artboard[]): GridState => {
  const { originX, originY, maxX, maxY } = boundsOf(artboards);

  if (
    originX !== prev.grid.originX ||
    originY !== prev.grid.originY ||
    // A removal is cheapest as a rebuild; adds and moves patch below.
    artboards.length < prev.bounds.size
  ) {
    const cells = new Map<string, string[]>();
    const bounds = new Map<string, Bounds>();

    for (const board of artboards) {
      bounds.set(board.id, board);
      insertInto(cells, board, board.id, originX, originY);
    }

    return {
      bounds,
      grid: {
        cells,
        cols: Math.max(0, Math.ceil((maxX - originX) / CELL)),
        originX,
        originY,
        rows: Math.max(0, Math.ceil((maxY - originY) / CELL)),
      },
    };
  }

  // Same origin, no removals: reinsert only what changed.
  const cells = new Map<string, string[]>(
    [...prev.grid.cells].map(([key, ids]) => [key, [...ids]]),
  );

  const bounds = new Map(prev.bounds);
  let maxCols = prev.grid.cols;
  let maxRows = prev.grid.rows;

  for (const board of artboards) {
    const before = prev.bounds.get(board.id);

    if (before && sameBounds(before, board)) {
      continue;
    }

    if (before) {
      removeFrom(cells, before, board.id, originX, originY);
    }

    bounds.set(board.id, board);
    const span = insertInto(cells, board, board.id, originX, originY);
    maxCols = Math.max(maxCols, span.maxCol + 1);
    maxRows = Math.max(maxRows, span.maxRow + 1);
  }

  return {
    bounds,
    grid: { cells, cols: maxCols, originX, originY, rows: maxRows },
  };
};

/** Ids in the inclusive cell range, each once, in first-seen order. An
 * artboard spanning several cells is drawn once, keyed by id. */
export const idsInCells = (
  grid: Grid,
  minCol: number,
  maxCol: number,
  minRow: number,
  maxRow: number,
): string[] => {
  const seen = new Set<string>();
  const ids: string[] = [];

  for (let col = minCol; col <= maxCol; col += 1) {
    for (let row = minRow; row <= maxRow; row += 1) {
      const cell = grid.cells.get(keyOf(col, row));

      if (cell) {
        for (const id of cell) {
          if (!seen.has(id)) {
            seen.add(id);
            ids.push(id);
          }
        }
      }
    }
  }

  return ids;
};
