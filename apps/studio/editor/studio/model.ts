/**
 * What the sources say about the selected artboard: its element tree, the
 * canvas nodes each element draws, and an element's style values. Parsed once
 * per source text, whatever asks.
 */

import { readLayers, readRendered, readStyle } from "areia/source";
import type { Layer, Rendered, StyleValue } from "areia/source";
import type { ProjectFiles } from "areia/project";

import type { StyleChange } from "./style-groups.tsx";

export interface Located {
  readonly layer: Layer;
  readonly parent: Layer | null;
  readonly siblings: readonly Layer[];
}

export const locateLayer = (
  layers: readonly Layer[],
  start: number,
  parent: Layer | null = null,
): Located | null => {
  for (const layer of layers) {
    if (layer.start === start) {
      return { layer, parent, siblings: layers };
    }

    if (layer.start < start && start < layer.end) {
      return locateLayer(layer.children, start, layer);
    }
  }

  return null;
};

/** Derived values of recent sources: one Layers render asks once per row. */
const derivedValues = new Map<string, Map<string, ReadonlyMap<string, StyleValue>>>();

/** How many source texts the derived values are kept for. */
const DERIVED_SOURCES = 8;

/** Every style property the element's own-file styles set, later winning. */
export const styleValues = (
  source: string,
  ids: readonly string[],
): ReadonlyMap<string, StyleValue> => {
  let perSource = derivedValues.get(source);

  if (!perSource) {
    perSource = new Map<string, ReadonlyMap<string, StyleValue>>();
    derivedValues.set(source, perSource);

    while (derivedValues.size > DERIVED_SOURCES) {
      const oldest = derivedValues.keys().next();

      if (oldest.done) {
        break;
      }

      derivedValues.delete(oldest.value);
    }
  }

  const key = ids.join("\0");
  const known = perSource.get(key);

  if (known !== undefined) {
    return known;
  }

  const values = new Map<string, StyleValue>();

  for (const id of ids) {
    try {
      for (const value of readStyle(source, id)) {
        values.set(value.property, value);
      }
    } catch {
      // A style from another file is that file's to edit.
    }
  }

  perSource.set(key, values);

  return values;
};

/** A plain number, as a style literal writes pixels. */
export const pixels = (value: StyleValue | undefined): number | null => {
  const found = /^(?<number>-?\d+(?:\.\d+)?)(?:px)?$/u.exec(value?.value ?? "")?.groups?.["number"];

  return found === undefined || value?.locked !== undefined ? null : Number(found);
};

/** Tags browsers already size with their padding and border counted in. */
const BORDER_BOXED = new Set(["button", "input", "select"]);

const AXES = {
  height: { max: "maxHeight", min: "minHeight", sides: [0, 2] },
  width: { max: "maxWidth", min: "minWidth", sides: [1, 3] },
} as const;

const PADDING = ["paddingTop", "paddingRight", "paddingBottom", "paddingLeft"] as const;

/** Pixels the padding and border add along one axis; null when not plain pixels. */
const edges = (
  values: ReadonlyMap<string, StyleValue>,
  sides: readonly [number, number],
): number | null => {
  const [top = "0", right = top, bottom = top, left = right] = (
    values.get("padding")?.value ?? "0"
  ).split(/\s+/u);

  const shorthand = [top, right, bottom, left];
  const style = values.get("borderStyle")?.value ?? "none";

  const border = style === "none" ? 0 : (pixels(values.get("borderWidth")) ?? Number.NaN);

  let total = 2 * border;

  for (const side of sides) {
    const written = values.get(PADDING[side] ?? "paddingTop")?.value ?? shorthand[side] ?? "0";
    total += Number(/^\d+(?:\.\d+)?(?=(?:px)?$)/u.exec(written)?.[0] ?? Number.NaN);
  }

  return Number.isNaN(total) ? null : total;
};

/**
 * What writing a size takes so the element ends up that big. Sizes on the
 * canvas and in the panel include padding and border, so the element counts
 * them too: what it already sets on the other side grows by as much, and a
 * limit that would cut the new size goes.
 */
export const sizeStyles = (
  values: ReadonlyMap<string, StyleValue>,
  tag: string,
  size: { readonly width?: number | string; readonly height?: number | string },
): StyleChange => {
  const sizing = values.get("boxSizing");

  if (sizing?.locked !== undefined) {
    return size;
  }

  const switches = sizing?.value !== "border-box" && !BORDER_BOXED.has(tag);
  const limits: [property: string, value: number | null][] = [];

  for (const axis of ["width", "height"] as const) {
    const { max, min, sides } = AXES[axis];
    const next = size[axis];

    if (next !== undefined) {
      // Not a number, and then neither limit is known to cut it.
      const written = Number(String(next).replace(/px$/u, ""));

      if ((pixels(values.get(min)) ?? 0) > written) {
        limits.push([min, null]);
      }

      if ((pixels(values.get(max)) ?? Infinity) < written) {
        limits.push([max, null]);
      }
    } else if (switches) {
      const added = edges(values, sides) ?? 0;

      for (const property of [axis, min, max]) {
        const held = pixels(values.get(property));

        if (added > 0 && held !== null) {
          limits.push([property, held + added]);
        }
      }
    }
  }

  return { ...size, boxSizing: "border-box", ...Object.fromEntries(limits) };
};

/** The one span of `base` that reads differently in `next`. */
const changedSpan = (base: string, next: string) => {
  let start = 0;

  while (start < base.length && start < next.length && base[start] === next[start]) {
    start += 1;
  }

  let tail = 0;

  while (
    tail < base.length - start &&
    tail < next.length - start &&
    base[base.length - 1 - tail] === next[next.length - 1 - tail]
  ) {
    tail += 1;
  }

  return { end: base.length - tail, start, text: next.slice(start, next.length - tail) };
};

/**
 * What typing `mine` over `base` leaves when the text reads `theirs` by now:
 * both changes when they touch different places, else the person's words.
 */
export const mergeText = (base: string, mine: string, theirs: string): string => {
  if (mine === base) {
    return theirs;
  }

  if (theirs === base) {
    return mine;
  }

  const [first, second] = [changedSpan(base, mine), changedSpan(base, theirs)].toSorted(
    (a, b) => a.start - b.start,
  );

  if (!first || !second || first.end > second.start || first.start === second.start) {
    return mine;
  }

  return (
    base.slice(0, first.start) +
    first.text +
    base.slice(first.end, second.start) +
    second.text +
    base.slice(second.end)
  );
};

export class SourceModel {
  private readonly layers = new Map<string, { source: string; layers: readonly Layer[] }>();
  private drawn: { files: ProjectFiles; entry: string; nodes: readonly Rendered[] } | null = null;

  /** The element tree of `file`; empty while it does not parse. */
  layersOf(files: ProjectFiles, file: string): readonly Layer[] {
    const source = String(files.get(file) ?? "");
    const known = this.layers.get(file);

    if (known?.source === source) {
      return known.layers;
    }

    let layers: readonly Layer[] = [];

    try {
      layers = readLayers(source);
    } catch {
      // The note names the broken file; its tree returns when it parses.
    }

    this.layers.set(file, { layers, source });

    return layers;
  }

  /** The canvas nodes `entry` draws, from what the frames show. */
  drawnBy(shown: ProjectFiles, entry: string): readonly Rendered[] {
    if (this.drawn?.files !== shown || this.drawn.entry !== entry) {
      this.drawn = { entry, files: shown, nodes: readRendered(shown, entry) };
    }

    return this.drawn.nodes;
  }
}
