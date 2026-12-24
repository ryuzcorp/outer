/** The selected artboard as it will be exported, small. */

import * as stylex from "@stylexjs/stylex";
import { atom, watch } from "ilha";

import { ExportError } from "./errors.ts";
import type { ExportSource } from "./frame.ts";
import { renderPicture } from "./picture.ts";
import { styles } from "./styles.ts";

/** How large the preview box is, in CSS pixels. */
const BOX = { height: 220, width: 420 };

interface Shown {
  readonly url: string | null;
  readonly error: string | null;
}

export interface PreviewProps {
  readonly source: ExportSource;
  readonly ms: number | null;
  readonly full: boolean;
  readonly transparent: boolean;
}

/** Drawn once when it mounts: give it a new key when what it shows changes. */
export const Preview = ({ full, ms, source, transparent }: PreviewProps) => {
  const shown = atom<Shown>({ error: null, url: null }, { snapshot: false });

  watch.once(({ signal }) => {
    const { height, name, width } = source.artboard;
    const shrink = Math.min(1, BOX.width / Math.max(1, width), BOX.height / Math.max(1, height));

    renderPicture(source, {
      full,
      ms,
      // Twice the box, so it stays sharp on dense screens.
      scale: Math.max(0.01, Math.min(4, shrink * 2)),
      signal,
      transparent,
    }).then(
      (blob) => {
        if (!signal.aborted) {
          shown.set({ error: null, url: URL.createObjectURL(blob) });
        }
      },
      (error) => {
        if (!signal.aborted) {
          const why = error instanceof ExportError ? error.message : `${name} could not be drawn.`;
          shown.set({ error: why, url: null });
        }
      },
    );

    return () => URL.revokeObjectURL(shown().url ?? "");
  });

  const { error, url } = shown();

  return (
    <div {...stylex.attrs(styles.preview, transparent && styles.checkered)}>
      {url === null ? (
        <p {...stylex.attrs(styles.note)} role="status">
          {error ?? "Drawing a preview…"}
        </p>
      ) : (
        <img alt={`Preview of ${source.artboard.name}`} src={url} {...stylex.attrs(styles.shot)} />
      )}
    </div>
  );
};
