/** The selected artboard's own settings, shown while nothing in it is selected. */

import * as stylex from "@stylexjs/stylex";
import type { Artboard } from "areia/stage";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";

import { Field } from "./field.tsx";

const styles = stylex.create({
  actions: { display: "flex", gap: 8 },
  heading: { fontSize: 13, fontWeight: 600, margin: 0 },
  hint: { color: colors.mutedForeground, fontSize: 12, margin: 0, overflowWrap: "anywhere" },
  root: { display: "flex", flexDirection: "column", gap: 8 },
});

const outline = button({ size: "sm", variant: "outline" });
const destructive = button({ size: "sm", variant: "destructive" });

export interface ArtboardActions {
  readonly rename: (id: string, name: string) => void;
  readonly resize: (id: string, width: number, height: number) => void;
  /** An empty address turns a page into an image. */
  readonly address: (id: string, path: string) => void;
  /** Zero length turns a video into an image. */
  readonly length: (id: string, milliseconds: number) => void;
  /** Say why a typed value did not apply. */
  readonly note: (message: string) => void;
  readonly duplicate: (id: string) => void;
  readonly remove: (id: string) => void;
}

const kindOf = (board: Artboard): string => {
  if (board.duration !== undefined) {
    return "Video";
  }

  return board.path === undefined ? "Image" : "Page";
};

/** A size or length someone typed, when it is one. */
const positive = (value: string): number | null => {
  const parsed = Number(value);

  return value !== "" && Number.isFinite(parsed) && parsed > 0 ? parsed : null;
};

/**
 * Seconds someone typed, when they name any. A comma reads as the decimal
 * point and a trailing s as the unit; only an empty value or zero clears
 * the length, anything else invalid keeps the old one.
 */
const secondsOf = (value: string): number | null => {
  // Only a really empty value clears: the unit alone is not a length.
  if (value.trim() === "") {
    return 0;
  }

  const cleaned = value.trim().replace(/s$/iu, "").trim().replace(",", ".");
  const parsed = Number(cleaned);

  return cleaned !== "" && Number.isFinite(parsed) && parsed >= 0 ? parsed : null;
};

export const ArtboardForm = ({
  board,
  actions,
}: {
  readonly board: Artboard;
  readonly actions: ArtboardActions;
}) => (
  <section {...stylex.attrs(styles.root)} aria-label="Artboard">
    <div>
      <h2 {...stylex.attrs(styles.heading)}>{kindOf(board)} artboard</h2>
      <p {...stylex.attrs(styles.hint)}>{board.file}</p>
    </div>
    <Field
      key={`${board.id}:name`}
      required
      label="Name"
      name="artboardName"
      onChange={(value) => {
        if (value !== "") {
          actions.rename(board.id, value);
        }
      }}
      value={board.name}
    />
    <Field
      key={`${board.id}:width`}
      required
      label="Width"
      name="artboardWidth"
      onChange={(value) => {
        const width = positive(value);

        if (width !== null) {
          actions.resize(board.id, Math.round(width), board.height);
        }
      }}
      value={String(board.width)}
    />
    <Field
      key={`${board.id}:height`}
      required
      label="Height"
      name="artboardHeight"
      onChange={(value) => {
        const height = positive(value);

        if (height !== null) {
          actions.resize(board.id, board.width, Math.round(height));
        }
      }}
      value={String(board.height)}
    />
    {board.duration === undefined ? (
      <Field
        key={`${board.id}:path`}
        label="Address"
        name="artboardPath"
        onChange={(value) => actions.address(board.id, value)}
        value={board.path ?? ""}
      />
    ) : (
      <Field
        key={`${board.id}:length`}
        label="Seconds"
        name="artboardLength"
        onChange={(value) => {
          const seconds = secondsOf(value);

          if (seconds === null) {
            actions.note(
              "Seconds takes a number like 8 or 7,5. Empty or 0 makes it an image again.",
            );
          } else {
            actions.length(board.id, Math.round(seconds * 1000));
          }
        }}
        value={String(board.duration / 1000)}
      />
    )}
    <div {...stylex.attrs(styles.actions)}>
      <button class={outline} onclick={() => actions.duplicate(board.id)} type="button">
        Duplicate
      </button>
      <button class={destructive} onclick={() => actions.remove(board.id)} type="button">
        Delete
      </button>
    </div>
  </section>
);
