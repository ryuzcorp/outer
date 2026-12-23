import * as stylex from "@stylexjs/stylex";
import type { ProjectFiles } from "areia/project";
import { findText, readStyle } from "areia/source";
import type { StyleValue } from "areia/source";
import { input } from "coatx/input";
import { textarea } from "coatx/textarea";
import { colors, radii } from "coatx/tokens.stylex";

import type { SelectedElement } from "./selection.ts";

const HEX = /^#[\da-f]{6}$/iu;

const styles = stylex.create({
  empty: { color: colors.mutedForeground, lineHeight: 1.5, margin: 0 },
  heading: { fontSize: 13, fontWeight: 600, margin: 0 },
  hint: {
    color: colors.mutedForeground,
    fontSize: 12,
    margin: 0,
    overflowWrap: "anywhere",
  },
  label: {
    color: colors.mutedForeground,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
  property: {
    alignItems: "center",
    columnGap: 8,
    display: "grid",
    gridTemplateColumns: "minmax(0, 1fr) minmax(0, 1.2fr)",
  },
  root: {
    backgroundColor: colors.card,
    borderColor: colors.border,
    borderRadius: radii.lg,
    borderStyle: "solid",
    borderWidth: 1,
    boxSizing: "border-box",
    display: "flex",
    flexDirection: "column",
    flexShrink: 0,
    fontSize: 13,
    gap: 12,
    overflowY: "auto",
    padding: 12,
    width: 300,
  },
  rootLight: { backgroundColor: "#ffffff", borderColor: "#e2e8f0" },
  textLight: { color: "#475569" },
  swatch: {
    backgroundColor: "transparent",
    borderWidth: 0,
    flexShrink: 0,
    height: 28,
    padding: 0,
    width: 28,
  },
  value: { alignItems: "center", display: "flex", gap: 6, minWidth: 0 },
});

const valueOf = (event: Event): string =>
  event.currentTarget instanceof HTMLInputElement ||
  event.currentTarget instanceof HTMLTextAreaElement
    ? event.currentTarget.value
    : "";

/**
 * The document owns the text, the DOM owns the keystrokes: the field shows
 * the element's current value, follows other people's edits, and never
 * overwrites what is being typed. `value` only paints an attribute, which
 * inputs and textareas ignore after their first paint, so the value rides
 * the property through a ref instead.
 */
const liveValue =
  (value: string) =>
  (element: HTMLInputElement | HTMLTextAreaElement | null): void => {
    if (element !== null && element !== document.activeElement && element.value !== value) {
      element.value = value;
    }
  };

interface PropertyProps {
  readonly dark: boolean;
  readonly onChange: (value: string) => void;
  readonly style: StyleValue;
}

const Property = ({ dark, onChange, style }: PropertyProps) => {
  const { locked, property, value } = style;
  const dim = !dark && styles.textLight;

  return (
    <label {...stylex.attrs(styles.property)}>
      <span {...stylex.attrs(styles.label, dim)} title={property}>
        {property}
      </span>
      {locked === undefined ? (
        <span {...stylex.attrs(styles.value)}>
          {HEX.test(value) ? (
            <input
              {...stylex.attrs(styles.swatch)}
              aria-label={`${property} colour`}
              onchange={(event: Event) => onChange(valueOf(event))}
              ref={liveValue(value)}
              type="color"
            />
          ) : null}
          <input
            class={input({ size: "sm" })}
            name={property}
            onchange={(event: Event) => onChange(valueOf(event))}
            ref={liveValue(value)}
          />
        </span>
      ) : (
        <span {...stylex.attrs(styles.label, dim)} title={locked}>
          🔒 {locked}
        </span>
      )}
    </label>
  );
};

export interface InspectorProps {
  readonly dark: boolean;
  readonly element: SelectedElement | null;
  readonly files: ProjectFiles;
  readonly onStyle: (id: string, property: string, value: string) => void;
  readonly onText: (value: string) => void;
}

export const Inspector = ({ dark, element, files, onStyle, onText }: InspectorProps) => {
  const root = dark ? styles.root : [styles.root, styles.rootLight];
  const dim = !dark && styles.textLight;

  if (!element) {
    return (
      <aside {...stylex.attrs(root)} aria-label="Inspector">
        <p {...stylex.attrs(styles.empty, dim)}>
          Click something on the canvas to edit it. Double-click text to type in place.
        </p>
      </aside>
    );
  }

  const { file, source } = element;
  const text = findText(files, file, source.start);

  return (
    <aside {...stylex.attrs(root)} aria-label="Inspector">
      <div>
        <h2 {...stylex.attrs(styles.heading)}>&lt;{source.tag}&gt;</h2>
        <p {...stylex.attrs(styles.hint, dim)}>{file}</p>
      </div>
      {text ? (
        <label>
          <span {...stylex.attrs(styles.label, dim)}>Text</span>
          <textarea
            class={textarea()}
            disabled={text.locked !== undefined}
            name="text"
            onchange={(event: Event) => onText(valueOf(event))}
            ref={liveValue(text.value)}
          />
          {text.locked === undefined ? null : (
            <p {...stylex.attrs(styles.hint, dim)}>🔒 {text.locked}</p>
          )}
        </label>
      ) : null}
      {source.styles.map((id) => (
        <section aria-label={id}>
          <h3 {...stylex.attrs(styles.heading)}>{id}</h3>
          {readStyle(String(files.get(file)), id).map((style) => (
            <Property
              dark={dark}
              key={`${file}:${source.start}:${id}.${style.property}`}
              onChange={(value: string) => onStyle(id, style.property, value)}
              style={style}
            />
          ))}
        </section>
      ))}
    </aside>
  );
};
