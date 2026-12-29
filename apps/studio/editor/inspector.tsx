/**
 * Properties of the selection: an element's text, grouped controls and every
 * style it has, or the artboard's own settings when no element is selected.
 */

import * as stylex from "@stylexjs/stylex";
import { resolveImport } from "areia/project";
import type { ProjectFiles } from "areia/project";
import {
  AUDIO_PROPS,
  displayMediaName,
  findText,
  mediaKind,
  mediaSpecifier,
  readAlt,
  readAudioProps,
  readStyle,
} from "areia/source";
import type { AudioProp, StyleValue } from "areia/source";
import type { Artboard } from "areia/stage";
import { button } from "coatx/button";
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

const previewButton = button({ size: "sm", variant: "outline" });

const styles = stylex.create({
  all: {
    borderTopColor: colors.border,
    borderTopStyle: "solid",
    borderTopWidth: 1,
    paddingTop: 8,
  },
  file: { alignItems: "center", display: "flex", gap: 8 },
  preview: {
    borderColor: colors.border,
    borderRadius: 8,
    borderStyle: "solid",
    borderWidth: 1,
    display: "block",
    maxHeight: 120,
    maxWidth: "100%",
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
  /** One media file as a data URL from the tab's checked bytes, or null. */
  readonly mediaUrl: (path: string) => string | null;
  /** Replace the selected picture's or sound's file with the person's file. */
  readonly onReplace: () => void;
  /** The selected picture's description changed. */
  readonly onAlt: (value: string) => void;
  /** One of the selected sound's own numbers changed. */
  readonly onAudioProp: (prop: AudioProp, value: number) => void;
}

/** A picture's preview, file and description, or a sound's file and numbers. */
const MediaFields = ({
  code,
  element,
  file,
  files,
  identity,
  mediaUrl,
  onAlt,
  onAudioProp,
  onReplace,
}: {
  readonly code: string;
  readonly element: SelectedElement;
  readonly file: string;
  readonly files: ProjectFiles;
  readonly identity: string;
  readonly mediaUrl: (path: string) => string | null;
  readonly onAlt: (value: string) => void;
  readonly onAudioProp: (prop: AudioProp, value: number) => void;
  readonly onReplace: () => void;
}) => {
  const { start } = element.source;
  const kind = mediaKind(code, start);

  if (kind === null) {
    return null;
  }

  const specifier = mediaSpecifier(code, start);
  const path = specifier === null ? null : resolveImport(files, file, specifier);
  const name = displayMediaName(code, start) ?? specifier ?? "file";
  const url = path === null ? null : mediaUrl(path);
  const alt = kind === "image" ? (readAlt(code, start) ?? "") : null;
  const audio = kind === "sound" ? (readAudioProps(code, start) ?? new Map()) : null;

  const number = (prop: AudioProp, value: number): void => {
    if (Number.isFinite(value)) {
      onAudioProp(prop, value);
    }
  };

  return (
    <div>
      {kind === "image" && url !== null ? (
        <img {...stylex.attrs(styles.preview)} alt="" src={url} />
      ) : null}
      <div {...stylex.attrs(styles.file)}>
        <p {...stylex.attrs(styles.hint)} title={path ?? specifier ?? ""}>
          {name}
        </p>
        <button class={previewButton} onclick={onReplace} type="button">
          Replace…
        </button>
      </div>
      {alt === null ? null : (
        <Field
          key={`${identity}:alt`}
          label="Description"
          locked={undefined}
          name="alt"
          onChange={onAlt}
          value={alt}
        />
      )}
      {audio === null
        ? null
        : [...AUDIO_PROPS].map((prop) => {
            const value = audio.get(prop);

            return value === undefined ? null : (
              <Field
                key={`${identity}:${prop}`}
                label={prop}
                locked={undefined}
                name={prop}
                onChange={(text) => {
                  if (text !== "") {
                    number(prop, Number(text));
                  }
                }}
                value={String(value)}
              />
            );
          })}
    </div>
  );
};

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

  // A picture or sound is named for its file, never its import alias.
  const media = mediaKind(code, source.start);

  let title = COMPONENT.test(source.tag) ? source.tag : kindName(source, code);

  if (media !== null) {
    title = displayMediaName(code, source.start) ?? kindName(source, code);
  }

  return (
    <aside {...stylex.attrs(styles.root)} aria-label="Inspector">
      <div>
        <h2 {...stylex.attrs(styles.heading)}>
          {title} <code {...stylex.attrs(styles.hint)}>&lt;{source.tag}&gt;</code>
        </h2>
        <p {...stylex.attrs(styles.hint)}>{file}</p>
      </div>
      <MediaFields
        code={code}
        element={element}
        file={file}
        files={files}
        identity={props.identity}
        mediaUrl={props.mediaUrl}
        onAlt={props.onAlt}
        onAudioProp={props.onAudioProp}
        onReplace={props.onReplace}
      />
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
      {COMPONENT.test(source.tag) && media === null ? (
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
