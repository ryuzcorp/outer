/**
 * The selected element on the canvas: where its outline sits, what a click on
 * a component's inside selects, what the layers list points at, and the drags
 * that move and resize it. Frames only measure marked nodes, so a component
 * is the box around the nodes it draws.
 */

import type { Rendered } from "areia/source";
import type { Artboard, FrameBox } from "areia/stage";

import type { SelectedElement } from "../selection.ts";
import { dragElement, resizeElement } from "./arrange.ts";
import type { Edge, Gesture, Marks, Move, MovePlan } from "./arrange.ts";
import { writeCard } from "./cards.ts";
import type { CardStore } from "./cards.ts";
import type { Commands } from "./commands.ts";
import type { FrameHost } from "./frames.ts";
import { locateLayer, pixels, styleValues } from "./model.ts";
import type { SourceModel } from "./model.ts";
import type { Studio } from "./store.ts";

/** A node a frame can measure. */
export interface Node {
  readonly mark: string;
  readonly copy: number;
}

/** The element a click names, in the file whose selection it becomes. */
export interface Pick {
  readonly file: string;
  readonly start: number;
  readonly copy: number;
}

/** More nodes than this and a component's box is measured from the first. */
const MEASURED = 24;

/**
 * A click inside a component selects the element of the artboard that draws
 * it, so editing moves that instance and never the component's insides.
 */
export const pickOf = (
  drawn: readonly Rendered[],
  entry: string,
  { file, start, copy }: Pick,
): Pick => {
  const node =
    drawn.find((found) => found.file === file && found.start === start && found.copy === copy) ??
    drawn.find((found) => found.file === file && found.start === start);

  if (!node || (node.file === entry && node.owner === node.start)) {
    return { copy, file, start };
  }

  return { copy: 0, file: entry, start: node.owner };
};

/** The nodes that draw the element at `start`: itself, or what it renders. */
export const nodesOf = (
  drawn: readonly Rendered[],
  entry: string,
  { file, start, copy }: Pick,
): readonly Node[] => {
  if (drawn.some((node) => node.file === file && node.start === start)) {
    return [{ copy, mark: `${file}:${String(start)}` }];
  }

  if (file !== entry) {
    return [{ copy, mark: `${file}:${String(start)}` }];
  }

  return drawn
    .filter((node) => node.owner === start && node.root)
    .slice(0, MEASURED)
    .map((node) => ({ copy: node.copy, mark: `${node.file}:${String(node.start)}` }));
};

const around = (boxes: readonly FrameBox[]): FrameBox | null => {
  const [first] = boxes;

  if (!first) {
    return null;
  }

  let { x, y } = first;
  let right = first.x + first.width;
  let bottom = first.y + first.height;

  for (const box of boxes) {
    x = Math.min(x, box.x);
    y = Math.min(y, box.y);
    right = Math.max(right, box.x + box.width);
    bottom = Math.max(bottom, box.y + box.height);
  }

  return { height: bottom - y, width: right - x, x, y };
};

export const measureNodes = async (
  host: FrameHost,
  nodes: readonly Node[],
): Promise<FrameBox | null> => {
  const measured = await Promise.all(nodes.map((node) => host.measure(node.mark, node.copy)));

  return around(measured.flatMap(({ box }) => (box ? [box] : [])));
};

const sameBox = (a: FrameBox | null, b: FrameBox | null): boolean =>
  a === b ||
  (a !== null &&
    b !== null &&
    a.x === b.x &&
    a.y === b.y &&
    a.width === b.width &&
    a.height === b.height);

export interface DirectContext {
  readonly studio: Studio;
  readonly model: SourceModel;
  readonly cards: () => CardStore;
  readonly host: (id: string) => FrameHost | undefined;
  /** The frame is still loading a newer build than the sources describe. */
  readonly busy: (id: string) => boolean;
  readonly board: () => Artboard | null;
  readonly element: () => SelectedElement | null;
  readonly commands: () => Commands;
  /** Follow a place in a file through everyone's edits. */
  readonly hold: (file: string, start: number) => () => number | null;
}

export interface Direct {
  /** Measure the selection again and draw its outline. */
  readonly outline: () => void;
  /** A build reached the artboard: outline it, and let a drag follow it. */
  readonly landed: () => void;
  /** Point at the element of the artboard starting at `start`. */
  readonly hover: (start: number | null) => void;
  readonly grabElement: (id: string, event: PointerEvent, surface: DOMRect) => Gesture | null;
  readonly grabHandle: (
    id: string,
    edge: Edge,
    event: PointerEvent,
    surface: DOMRect,
  ) => Gesture | null;
}

export const createDirect = (context: DirectContext): Direct => {
  const { studio, model } = context;
  let outlined = 0;
  let hovered = 0;
  let hoveredOn: string | null = null;
  let dragging: Move | null = null;

  const nodes = (board: Artboard, at: Pick): readonly Node[] =>
    nodesOf(model.drawnBy(studio.state().shown, board.file), board.file, at);

  const outline = (): void => {
    const board = context.board();
    const element = context.element();
    const host = board && context.host(board.id);
    outlined += 1;
    const turn = outlined;

    if (!board || !element || !host || context.busy(board.id)) {
      return;
    }

    const at = { copy: element.copy, file: element.file, start: element.source.start };
    const resizable = !/^[A-Z]|\./u.test(element.source.tag);

    void measureNodes(host, nodes(board, at)).then(
      (box) => {
        const value = context.cards().values.get(board.id);

        if (turn === outlined && value) {
          writeCard(context.cards(), board.id, {
            resizable,
            ...(sameBox(value.box, box) ? null : { box }),
          });
        }
      },
      () => {
        // A frame between builds answers the next measure.
      },
    );
  };

  const point = (id: string | null, box: FrameBox | null): void => {
    if (hoveredOn !== null && hoveredOn !== id) {
      writeCard(context.cards(), hoveredOn, { hover: null });
    }

    hoveredOn = id;

    if (id !== null) {
      writeCard(context.cards(), id, { hover: box });
    }
  };

  const hover = (start: number | null): void => {
    const board = context.board();
    const host = board && context.host(board.id);
    hovered += 1;
    const turn = hovered;

    if (start === null || !board || !host) {
      point(null, null);

      return;
    }

    void measureNodes(host, nodes(board, { copy: 0, file: board.file, start })).then(
      (box) => {
        if (turn === hovered) {
          point(board.id, box);
        }
      },
      () => {
        // Nothing to point at while the frame reloads.
      },
    );
  };

  /** The selected element on board `id`, with its box, when it is on screen. */
  const grabbed = (id: string) => {
    const board = context.board();
    const element = context.element();
    const box = context.cards().values.get(id)?.box ?? null;

    // While a newer build loads, the box describes the old one.
    return board?.id === id && element && box && !context.busy(id) ? { board, box, element } : null;
  };

  const show = (id: string) => (marks: Marks | null) => {
    writeCard(context.cards(), id, { marks });
  };

  /** The grabbed element is still there and still the selected one. */
  const stillSelected = (held: () => number | null): boolean => {
    const at = held();

    return at !== null && context.element()?.source.start === at;
  };

  /**
   * Where the drag can take the element: an offset, or a place in its parent.
   * Read from the sources and the frame as they are now, so it can be asked
   * again after others' edits.
   */
  const planFor = async (
    board: Artboard,
    held: () => number | null,
    copy: number,
  ): Promise<MovePlan | null> => {
    const host = context.host(board.id);
    const start = held();
    const { files } = studio.state();

    const found = start === null ? null : locateLayer(model.layersOf(files, board.file), start);

    if (!host || start === null || !found) {
      return null;
    }

    // Every offset is used before the first await: others' edits shift them.
    const measure = (at: number, of = 0): Promise<FrameBox | null> =>
      measureNodes(host, nodes(board, { copy: of, file: board.file, start: at }));

    const values = styleValues(String(files.get(board.file) ?? ""), found.layer.styles);
    const position = values.get("position")?.value;

    if (position === "absolute" || position === "fixed") {
      const [box, parent] = await Promise.all([
        measure(start, copy),
        found.parent ? measure(found.parent.start) : null,
      ]);

      return box
        ? {
            box,
            kind: "offset",
            left: pixels(values.get("left")) ?? Math.round(box.x - (parent?.x ?? 0)),
            top: pixels(values.get("top")) ?? Math.round(box.y - (parent?.y ?? 0)),
          }
        : null;
    }

    const siblings = await Promise.all(
      found.siblings.map(async (layer) => {
        const sibling = {
          dragged: layer.start === start,
          held: context.hold(board.file, layer.start),
        };

        const box = await measure(layer.start);

        return box ? { ...sibling, box } : null;
      }),
    );

    const measured = siblings.flatMap((sibling) => sibling ?? []);
    const [first, second] = measured;

    // Side by side when the second sibling starts right of the first.
    const row =
      first !== undefined &&
      second !== undefined &&
      second.box.x >= first.box.x + first.box.width - 1 &&
      second.box.y < first.box.y + first.box.height;

    return { kind: "order", row, siblings: measured };
  };

  return {
    grabElement: (id, event, surface) => {
      const found = grabbed(id);

      if (!found || found.element.file !== found.board.file) {
        return null;
      }

      const { board, box, element } = found;
      const { start } = element.source;

      const layer = locateLayer(model.layersOf(studio.state().files, board.file), start);

      if (!layer || layer.layer.locked !== undefined) {
        return null;
      }

      // The offsets of the press go stale when someone else edits above them,
      // so the release asks where the elements are by then.
      const held = context.hold(board.file, start);

      dragging = dragElement(
        { box, event, show: show(id), surface, width: board.width },
        () => planFor(board, held, element.copy),
        {
          offset: (left, top) => {
            if (stillSelected(held)) {
              context.commands().styles({ left, top });
            }
          },
          order: (target, place) => {
            const from = held();
            const to = target.held();

            if (from !== null && to !== null) {
              context.commands().move(from, to, place);
            }
          },
        },
      );

      return dragging;
    },
    grabHandle: (id, edge, event, surface) => {
      const found = grabbed(id);

      if (!found) {
        return null;
      }

      const held = context.hold(found.element.file, found.element.source.start);

      return resizeElement(
        {
          box: found.box,
          event,
          show: show(id),
          surface,
          width: found.board.width,
        },
        edge,
        (size) => {
          if (!stillSelected(held)) {
            return;
          }

          const element = context.element();

          const values = element
            ? styleValues(
                String(studio.state().files.get(element.file) ?? ""),
                element.source.styles,
              )
            : null;

          const minWidth = values ? pixels(values.get("minWidth")) : null;
          const minHeight = values ? pixels(values.get("minHeight")) : null;

          context.commands().styles({
            ...size,
            // Measured boxes are border-boxes; without this, padding and border
            // grow the element on every resize.
            ...(values?.get("boxSizing")?.locked === undefined
              ? { boxSizing: "border-box" }
              : null),
            ...(size.width !== undefined && minWidth !== null && size.width < minWidth
              ? { minWidth: null }
              : null),
            ...(size.height !== undefined && minHeight !== null && size.height < minHeight
              ? { minHeight: null }
              : null),
          });
        },
      );
    },
    hover,
    landed: () => {
      outline();
      dragging?.replan();
    },
    outline,
  };
};
