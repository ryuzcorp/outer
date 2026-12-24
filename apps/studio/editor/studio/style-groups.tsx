/** The grouped controls for one element's common properties. */

import * as stylex from "@stylexjs/stylex";
import type { StyleValue } from "areia/source";
import { colors } from "coatx/tokens.stylex";

import { Field, Segments, Select } from "./field.tsx";
import { pixels } from "./model.ts";

const styles = stylex.create({
  group: {
    borderTopColor: colors.border,
    borderTopStyle: "solid",
    borderTopWidth: 1,
    display: "flex",
    flexDirection: "column",
    gap: 6,
    paddingTop: 8,
  },
  heading: { fontSize: 12, fontWeight: 600, margin: 0 },
});

const NUMBER = /^[+-]?(?:\d+\.?\d*|\.\d+)$/u;

export type StyleChange = Readonly<Record<string, string | number | null>>;

/** What a typed value writes: empty removes, a bare number stays a number. */
export const styleChange = (property: string, value: string) => {
  let written: string | number | null = null;

  if (value !== "") {
    written = NUMBER.test(value) ? Number(value) : value;
  }

  return { [property]: written } satisfies StyleChange;
};

const ALIGN = [
  ["stretch", "Stretch"],
  ["flex-start", "Start"],
  ["center", "Center"],
  ["flex-end", "End"],
  ["baseline", "Baseline"],
] as const;

const JUSTIFY = [
  ["flex-start", "Start"],
  ["center", "Center"],
  ["flex-end", "End"],
  ["space-between", "Space between"],
  ["space-around", "Space around"],
  ["space-evenly", "Space evenly"],
] as const;

const WEIGHTS = [
  ["300", "Light"],
  ["400", "Regular"],
  ["500", "Medium"],
  ["600", "Semibold"],
  ["700", "Bold"],
  ["800", "Extra bold"],
  ["900", "Black"],
] as const;

export interface StyleGroupsProps {
  /** Every property the element's styles set, later styles winning. */
  readonly values: ReadonlyMap<string, StyleValue>;
  /** Show direction, gap and alignment: the element holds others. */
  readonly layout: boolean;
  readonly onChange: (change: StyleChange) => void;
}

export const StyleGroups = ({ values, layout, onChange }: StyleGroupsProps) => {
  const read = (property: string) => {
    const found = values.get(property);

    return found?.locked === undefined
      ? { locked: undefined, value: found?.value ?? "" }
      : { locked: found.locked, value: "" };
  };

  const field = (property: string, label: string, color = false) => (
    <Field
      key={property}
      {...read(property)}
      color={color}
      label={label}
      name={property}
      onChange={(value) => onChange(styleChange(property, value))}
    />
  );

  const sizeChange = (property: "height" | "width", value: string) => {
    const change = styleChange(property, value);

    if (value !== "") {
      const px = NUMBER.test(value) ? Number(value) : null;
      const minProp = property === "width" ? "minWidth" : "minHeight";
      const min = pixels(values.get(minProp));

      return {
        ...change,
        // Match the canvas box model so typed sizes agree with rendered pixels.
        ...(read("boxSizing").locked === undefined ? { boxSizing: "border-box" } : null),
        ...(px !== null && min !== null && px < min ? { [minProp]: null } : null),
      } satisfies StyleChange;
    }

    const other = property === "width" ? "height" : "width";

    return (
      read(other).value === "" && read("boxSizing").value === "border-box"
        ? { ...change, boxSizing: null }
        : change
    ) satisfies StyleChange;
  };

  const sizeField = (property: "height" | "width", label: string) => (
    <Field
      key={property}
      {...read(property)}
      label={label}
      name={property}
      onChange={(value) => onChange(sizeChange(property, value))}
    />
  );

  const direction = read("flexDirection");

  return (
    <>
      {layout ? (
        <section {...stylex.attrs(styles.group)} aria-label="Layout">
          <h3 {...stylex.attrs(styles.heading)}>Layout</h3>
          <Segments
            label="Direction"
            locked={direction.locked}
            onChange={(value) =>
              onChange(
                value === ""
                  ? { display: null, flexDirection: null }
                  : { display: "flex", flexDirection: value },
              )
            }
            options={[
              ["row", "Row"],
              ["column", "Column"],
            ]}
            value={read("display").value === "flex" ? direction.value || "row" : ""}
          />
          {field("gap", "Gap")}
          {field("padding", "Padding")}
          <Select
            {...read("alignItems")}
            label="Align"
            name="alignItems"
            onChange={(value) => onChange(styleChange("alignItems", value))}
            options={ALIGN}
          />
          <Select
            {...read("justifyContent")}
            label="Justify"
            name="justifyContent"
            onChange={(value) => onChange(styleChange("justifyContent", value))}
            options={JUSTIFY}
          />
        </section>
      ) : null}
      <section {...stylex.attrs(styles.group)} aria-label="Size">
        <h3 {...stylex.attrs(styles.heading)}>Size</h3>
        {sizeField("width", "Width")}
        {sizeField("height", "Height")}
        {layout ? null : field("padding", "Padding")}
      </section>
      <section {...stylex.attrs(styles.group)} aria-label="Text style">
        <h3 {...stylex.attrs(styles.heading)}>Text style</h3>
        {field("fontSize", "Size")}
        <Select
          {...read("fontWeight")}
          label="Weight"
          name="fontWeight"
          onChange={(value) => onChange(styleChange("fontWeight", value))}
          options={WEIGHTS}
        />
        {field("lineHeight", "Line height")}
        <Segments
          label="Align text"
          locked={read("textAlign").locked}
          onChange={(value) => onChange(styleChange("textAlign", value))}
          options={[
            ["left", "Left"],
            ["center", "Center"],
            ["right", "Right"],
          ]}
          value={read("textAlign").value}
        />
        {field("color", "Color", true)}
      </section>
      <section {...stylex.attrs(styles.group)} aria-label="Box">
        <h3 {...stylex.attrs(styles.heading)}>Box</h3>
        {field("backgroundColor", "Background", true)}
        <Field
          {...read("borderWidth")}
          label="Border"
          name="borderWidth"
          onChange={(value) =>
            onChange(
              value === ""
                ? { borderStyle: null, borderWidth: null }
                : { ...styleChange("borderWidth", value), borderStyle: "solid" },
            )
          }
        />
        {field("borderColor", "Border color", true)}
        {field("borderRadius", "Radius")}
        {field("opacity", "Opacity")}
      </section>
    </>
  );
};
