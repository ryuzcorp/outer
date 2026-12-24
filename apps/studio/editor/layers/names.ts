/** What people call an element: its kind, never its tag. */

import type { Layer } from "areia/source";

import { styleValues } from "../studio/model.ts";

const HEADING = /^h[1-6]$/u;

const TAG_NAMES: ReadonlyMap<string, string> = new Map([
  ["a", "Link"],
  ["button", "Button"],
  ["hr", "Line"],
  ["img", "Image"],
  ["li", "List item"],
  ["ol", "List"],
  ["p", "Text"],
  ["span", "Text"],
  ["ul", "List"],
]);

/** A plain box is told apart by how it lays out and looks. */
const boxName = (styles: readonly string[], code: string): string => {
  const values = styleValues(code, styles);
  const value = (property: string): string | undefined => values.get(property)?.value;
  const display = value("display");

  if (display === "grid") {
    return "Grid";
  }

  if (display === "flex" || display === "inline-flex") {
    return value("flexDirection") === "column" ? "Column" : "Row";
  }

  if (value("borderRadius") === "50%") {
    return "Circle";
  }

  return Number(value("height")) <= 4 ? "Line" : "Box";
};

/** The kind of an element written in `code`; a component keeps its own name. */
export const kindName = (layer: Pick<Layer, "styles" | "tag">, code: string): string => {
  if (HEADING.test(layer.tag)) {
    return "Heading";
  }

  const named = TAG_NAMES.get(layer.tag);

  if (named !== undefined) {
    return named;
  }

  return layer.tag === "div" ? boxName(layer.styles, code) : layer.tag;
};
