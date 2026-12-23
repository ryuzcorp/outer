import type { Artboard } from "areia/stage";
import { expect, test } from "vite-plus/test";

import { CELL, cellsFor, emptyGridState, idsInCells, updateGrid } from "../editor/studio/grid.ts";

const board = (id: string, x: number, y: number, w = 800, h = 600): Artboard =>
  // SAFETY: grid math reads only id, x, y, width and height; the geometry fields are all present.
  ({ height: h, id, width: w, x, y }) as Artboard;

test("cells start at the minimum bounds, so negatives work", () => {
  const state = updateGrid(emptyGridState(), [
    board("a", -1500, -100, 800, 600),
    board("b", 500, 200),
  ]);

  expect(state.grid.originX).toBe(-1500);
  expect(state.grid.originY).toBe(-100);
  expect(cellsFor(board("a", -1500, -100, 800, 600), -1500, -100)).toEqual({
    maxCol: 0,
    maxRow: 0,
    minCol: 0,
    minRow: 0,
  });
  // b spans x 500..1300: cols 1..2 from origin -1500.
  const span = cellsFor(board("b", 500, 200), -1500, -100);
  expect(span.minCol).toBe(1);
  expect(span.maxCol).toBe(2);
});

test("a board spanning cells is listed once", () => {
  const big = board("big", 0, 0, CELL * 2 + 100, CELL + 50);
  const state = updateGrid(emptyGridState(), [big]);
  const ids = idsInCells(state.grid, 0, 3, 0, 2);

  expect(ids).toEqual(["big"]);
});

test("only changed artboards are reinserted", () => {
  const first = updateGrid(emptyGridState(), [board("a", 0, 0), board("b", 5000, 0)]);

  const cellsBefore = first.grid.cells;
  const second = updateGrid(first, [board("a", 0, 0), board("b", 5100, 100)]);

  expect(second.grid.cells).not.toBe(cellsBefore);
  expect(idsInCells(second.grid, 0, 6, 0, 1).toSorted()).toEqual(["a", "b"]);
  // a's cell still holds only a.
  expect(second.grid.cells.get("0,0")).toEqual(["a"]);
});

test("moving past the edge moves the origin and rebuilds", () => {
  const first = updateGrid(emptyGridState(), [board("a", 0, 0)]);
  const second = updateGrid(first, [board("a", -2000, -500)]);

  expect(second.grid.originX).toBe(-2000);
  expect(second.grid.originY).toBe(-500);
  expect(idsInCells(second.grid, 0, 0, 0, 0)).toEqual(["a"]);
});

test("removal drops the id from every cell", () => {
  const first = updateGrid(emptyGridState(), [board("a", 0, 0, CELL * 3, CELL), board("b", 0, 0)]);

  const second = updateGrid(first, [board("b", 0, 0)]);

  expect(idsInCells(second.grid, 0, 10, 0, 2)).toEqual(["b"]);
});

test("empty artboards give an empty grid", () => {
  const state = updateGrid(emptyGridState(), []);

  expect(state.grid.cols).toBe(0);
  expect(idsInCells(state.grid, 0, 5, 0, 5)).toEqual([]);
});
