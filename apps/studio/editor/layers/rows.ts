import type { Layer, Place } from "areia/source";
import type { Artboard } from "areia/stage";

import { pixels, styleValues } from "../studio/model.ts";

interface RowBase {
  /** Stable while the tree keeps its shape: an artboard id or a path. */
  readonly key: string;
  readonly level: number;
  readonly setSize: number;
  readonly position: number;
  /** The parent row's index, -1 for an artboard. */
  readonly parent: number;
  /** Null when the row has nothing to show or hide. */
  readonly expanded: boolean | null;
}

export type Row = RowBase &
  (
    | { readonly kind: "artboard"; readonly board: Artboard }
    | { readonly kind: "layer"; readonly layer: Layer }
  );

/** Elements that take others inside even while they are still empty. */
const CONTAINERS = new Set([
  "article",
  "aside",
  "div",
  "footer",
  "form",
  "header",
  "li",
  "main",
  "nav",
  "ol",
  "section",
  "ul",
]);

/** An empty `div` styled as a circle or a line. */
const isGraphic = (layer: Layer, code: string): boolean => {
  if (layer.tag !== "div" || layer.styles.length === 0) {
    return false;
  }

  const values = styleValues(code, layer.styles);
  const display = values.get("display")?.value;

  if (display === "grid" || display === "flex" || display === "inline-flex") {
    return false;
  }

  if (values.get("borderRadius")?.value === "50%") {
    return true;
  }

  const height = pixels(values.get("height"));

  return height !== null && height <= 4;
};

/** Elements whose words are their content, whatever sits among them. */
const TEXT_ELEMENTS = new Set(["h1", "h2", "h3", "h4", "h5", "h6", "p"]);

/**
 * Elements that take new ones inside: boxes, even empty ones, and whatever
 * already holds elements. Not text (a line break holds nothing), circles,
 * lines, images or components without children.
 */
export const isContainer = (layer: Layer, code: string): boolean => {
  if (layer.component) {
    return layer.children.length > 0;
  }

  if (TEXT_ELEMENTS.has(layer.tag)) {
    return false;
  }

  return (
    layer.children.some((child) => child.tag !== "br") ||
    (CONTAINERS.has(layer.tag) && !isGraphic(layer, code))
  );
};

export const layerKey = (path: readonly number[]): string => `l:${path.join(".")}`;

/** The row's DOM id, naming it for the tree's active descendant. */
export const rowId = (key: string): string =>
  `layers-row-${key.replaceAll(/[^a-z0-9_-]+/giu, "-")}`;

/**
 * The visible rows: every artboard, and under the selected one its element
 * tree except the branches the person closed.
 */
export const buildRows = (
  artboards: readonly Artboard[],
  selected: string | null,
  layers: readonly Layer[],
  closed: ReadonlySet<string>,
): Row[] => {
  const rows: Row[] = [];

  const walk = (
    children: readonly Layer[],
    path: readonly number[],
    level: number,
    parent: number,
  ): void => {
    for (const [index, layer] of children.entries()) {
      const at = [...path, index];
      const key = layerKey(at);
      const expanded = layer.children.length === 0 ? null : !closed.has(key);

      rows.push({
        expanded,
        key,
        kind: "layer",
        layer,
        level,
        parent,
        position: index + 1,
        setSize: children.length,
      });

      if (expanded) {
        walk(layer.children, at, level + 1, rows.length - 1);
      }
    }
  };

  for (const [index, board] of artboards.entries()) {
    const open = board.id === selected && !closed.has(`a:${board.id}`);

    rows.push({
      board,
      expanded: board.id === selected ? open : false,
      key: `a:${board.id}`,
      kind: "artboard",
      level: 1,
      parent: -1,
      position: index + 1,
      setSize: artboards.length,
    });

    if (open) {
      walk(layers, [], 2, rows.length - 1);
    }
  }

  return rows;
};

/** Where a drag over `row` would put the element, by the pointer's height in it. */
export const placeIn = (layer: Layer, fraction: number, code: string): Place => {
  if (isContainer(layer, code)) {
    if (fraction < 0.25) {
      return "before";
    }

    return fraction > 0.75 ? "after" : "inside";
  }

  return fraction < 0.5 ? "before" : "after";
};

/** True when `start` is `layer` or sits anywhere inside it. */
export const holds = (layer: Layer, start: number): boolean =>
  layer.start <= start && start < layer.end;
