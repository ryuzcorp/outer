/**
 * Properties of the selection: an element's text, grouped controls and every
 * style it has, or the artboard's own settings when no element is selected.
 */

import * as stylex from "@stylexjs/stylex";
import type { ProjectFiles } from "areia/project";
import { findText, readStyle } from "areia/source";
import type { StyleValue } from "areia/source";
import type { Artboard } from "areia/stage";
import { textarea } from "coatx/textarea";
import { colors } from "coatx/tokens.stylex";

import type { SelectedElement } from "./selection.ts";
import { ArtboardForm } from "./studio/artboard-form.tsx";
import type { ArtboardActions } from "./studio/artboard-form.tsx";
import { Field, follow, resync, valueOf } from "./studio/field.tsx";
import { kindName } from "./layers/names.ts";
import { StyleGroups } from "./studio/style-groups.tsx";
import type { StyleChange } from "./studio/style-groups.tsx";

const HEX = /^#[\da-f]{6}$/iu;

/** Capitalised and member tags are components. */
const COMPONENT = /^[A-Z]|\./u;

const styles = stylex.create({
  all: {
    borderTopColor: colors.border,
    borderTopStyle: "solid",
    borderTopWidth: 1,
    paddingTop: 8,
  },
  empty: { color: colors.mutedForeground, lineHeight: 1.5, margin: 0 },
  heading: { fontSize: 13, fontWeight: 600, margin: 0 },
  hint: {
    color: colors.mutedForeground,
    fontSize: 12,
    margin: 0,
    overflowWrap: "anywhere",
  },
  label: { color: colors.mutedForeground },
  root: {
    // No card of its own: the panel paints the one background.
    boxSizing: "border-box",
    display: "flex",
    flexDirection: "column",
    flexGrow: 1,
    fontSize: 13,
    gap: 12,
    minHeight: 0,
    overflowY: "auto",
    padding: 12,
  },
  sheet: { display: "flex", flexDirection: "column", gap: 6, marginTop: 8 },
  summary: { cursor: "pointer", fontSize: 12, fontWeight: 600 },
});

/** What the Text field read when the person went into it. */
const baseOf = (event: Event): string =>
  event.currentTarget instanceof HTMLTextAreaElement
    ? (event.currentTarget.dataset["base"] ?? "")
    : "";

/** One namespace's properties, and the namespace they belong to. */
interface Sheet {
  readonly id: string;
  readonly values: readonly StyleValue[];
}

const sheetsOf = (source: string, ids: readonly string[]): Sheet[] =>
  ids.flatMap((id) => {
    try {
      return [{ id, values: readStyle(source, id) }];
    } catch {
      // A style from another file is that file's to edit.
      return [];
    }
  });

export interface InspectorProps {
  readonly element: SelectedElement | null;
  /** One name for the life of the selection: fields key off this, not offsets. */
  readonly identity: string;
  /** The element holds others, so it has a layout. */
  readonly layout: boolean;
  /** The selected artboard, shown when no element is. */
  readonly board: Artboard | null;
  readonly files: ProjectFiles;
  readonly onStyle: (id: string, property: string, value: string) => void;
  readonly onStyles: (change: StyleChange) => void;
  /** The Text field changed `base`, what it read when typing began, to `value`. */
  readonly onText: (value: string, base: string) => void;
  /** Words being typed into the Text field; null once it is left. */
  readonly onTyping: (draft: { readonly value: string; readonly base: string } | null) => void;
  readonly artboard: ArtboardActions;
}

export const Inspector = (props: InspectorProps) => {
  const { element, files } = props;

  if (!element) {
    return (
      <aside {...stylex.attrs(styles.root)} aria-label="Inspector">
        {props.board ? <ArtboardForm actions={props.artboard} board={props.board} /> : null}
        <p {...stylex.attrs(styles.empty)}>
          Click something on the canvas to edit it. Double-click text to type in place.
        </p>
      </aside>
    );
  }

  const { file, source } = element;
  const code = String(files.get(file));
  const text = findText(files, file, source.start);
  const sheets = sheetsOf(code, source.styles);

  const values = new Map(
    sheets.flatMap((sheet) => sheet.values.map((value) => [value.property, value] as const)),
  );

  return (
    <aside {...stylex.attrs(styles.root)} aria-label="Inspector">
      <div>
        <h2 {...stylex.attrs(styles.heading)}>
          {COMPONENT.test(source.tag) ? source.tag : kindName(source, code)}{" "}
          <code {...stylex.attrs(styles.hint)}>&lt;{source.tag}&gt;</code>
        </h2>
        <p {...stylex.attrs(styles.hint)}>{file}</p>
      </div>
      {text ? (
        <label>
          <span {...stylex.attrs(styles.label)}>Text</span>
          <textarea
            class={textarea()}
            disabled={text.locked !== undefined}
            name="text"
            onblur={(event: FocusEvent) => {
              props.onTyping(null);
              resync(event);
            }}
            onchange={(event: Event) => props.onText(valueOf(event), baseOf(event))}
            onfocus={(event: FocusEvent) => {
              const field = event.currentTarget;

              if (field instanceof HTMLTextAreaElement) {
                field.dataset["base"] = field.value;
              }
            }}
            oninput={(event: Event) =>
              props.onTyping({ base: baseOf(event), value: valueOf(event) })
            }
            ref={follow(text.value)}
          />
          {text.locked === undefined ? null : (
            <p {...stylex.attrs(styles.hint)}>
              Locked: this text {text.locked}. Change it in the code.
            </p>
          )}
        </label>
      ) : null}
      {COMPONENT.test(source.tag) ? (
        <p {...stylex.attrs(styles.empty)}>
          This is a component. Double-click it on the canvas to edit inside it.
        </p>
      ) : (
        <StyleGroups
          key={props.identity}
          layout={props.layout}
          onChange={props.onStyles}
          tag={source.tag}
          values={values}
        />
      )}
      {sheets.length > 0 ? (
        <details {...stylex.attrs(styles.all)}>
          <summary {...stylex.attrs(styles.summary)}>All styles</summary>
          {sheets.map((sheet) => (
            <section key={sheet.id} {...stylex.attrs(styles.sheet)} aria-label={sheet.id}>
              <h3 {...stylex.attrs(styles.heading)}>{sheet.id}</h3>
              {sheet.values.map((style) => (
                <Field
                  color={HEX.test(style.value)}
                  key={`${props.identity}:${sheet.id}.${style.property}`}
                  label={style.property}
                  locked={style.locked}
                  name={style.property}
                  onChange={(value) => {
                    if (value === "") {
                      props.onStyles({ [style.property]: null });
                    } else {
                      props.onStyle(sheet.id, style.property, value);
                    }
                  }}
                  value={style.value}
                />
              ))}
            </section>
          ))}
        </details>
      ) : null}
    </aside>
  );
};
