/**
 * What the sources say about the selected artboard: its element tree, the
 * canvas nodes each element draws, and an element's style values. Parsed once
 * per source text, whatever asks.
 */

import { readLayers, readRendered, readStyle } from "areia/source";
import type { Layer, Rendered, StyleValue } from "areia/source";
import type { ProjectFiles } from "areia/project";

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

/** Every style property the element's own-file styles set, later winning. */
export const styleValues = (
  source: string,
  ids: readonly string[],
): ReadonlyMap<string, StyleValue> => {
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

  return values;
};

/** A plain number, as a style literal writes pixels. */
export const pixels = (value: StyleValue | undefined): number | null => {
  const found = /^(?<number>-?\d+(?:\.\d+)?)(?:px)?$/u.exec(value?.value ?? "")?.groups?.["number"];

  return found === undefined || value?.locked !== undefined ? null : Number(found);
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
