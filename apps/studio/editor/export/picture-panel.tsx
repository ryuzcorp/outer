/** The selected artboard as a PNG. */

import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";

import { download, fileName } from "./files.ts";
import type { ExportSource } from "./frame.ts";
import { JobFooter } from "./job-footer.tsx";
import { useJob } from "./job.ts";
import { renderPicture } from "./picture.ts";
import { Preview } from "./preview.tsx";
import { styles } from "./styles.ts";

export const PicturePanel = ({
  onBusy,
  source,
  time,
}: {
  readonly onBusy: (busy: boolean) => void;
  readonly source: ExportSource;
  /** Where the artboard's timeline stands, in milliseconds. */
  readonly time: number;
}) => {
  const scale = atom(2);
  const full = atom(false);
  const transparent = atom(false);
  const job = useJob(onBusy, true);
  const board = source.artboard;

  // A timeline artboard shows its current moment; anything else, all of it
  // after its entrance.
  const ms = board.duration === undefined ? null : time;

  const save = (): void => {
    const size = scale();
    const name = fileName(board.name, "png", size === 1 ? "" : `@${String(size)}x`);

    void job.run(async ({ signal }) => {
      const blob = await renderPicture(source, {
        full: full(),
        ms,
        scale: size,
        signal,
        transparent: transparent(),
      });

      download(blob, name);

      return { message: `Saved ${name}.` };
    });
  };

  const width = String(Math.round(board.width * scale()));

  const pixels = full()
    ? `${width} px wide`
    : `${width} × ${String(Math.round(board.height * scale()))} px`;

  return (
    <div {...stylex.attrs(styles.panel)} data-export-picture="">
      <Preview
        key={`${String(full())}:${String(transparent())}`}
        full={full()}
        ms={ms}
        source={source}
        transparent={transparent()}
      />
      <p {...stylex.attrs(styles.note)}>
        {ms === null
          ? `${board.name}, ${pixels}`
          : `${board.name} at ${(ms / 1000).toFixed(2)} s, ${pixels}`}
      </p>
      <label {...stylex.attrs(styles.field)}>
        Size
        <select
          {...stylex.attrs(styles.select)}
          name="scale"
          onchange={(event) => scale.set(Number(event.currentTarget.value))}
          value={String(scale())}
        >
          <option value="1">1x</option>
          <option value="2">2x</option>
          <option value="3">3x</option>
        </select>
      </label>
      {board.duration === undefined ? (
        <label {...stylex.attrs(styles.check)}>
          <input
            checked={full()}
            name="full"
            onchange={(event) => full.set(event.currentTarget.checked)}
            type="checkbox"
          />
          Whole page, as tall as its content
        </label>
      ) : null}
      <label {...stylex.attrs(styles.check)}>
        <input
          checked={transparent()}
          name="transparent"
          onchange={(event) => transparent.set(event.currentTarget.checked)}
          type="checkbox"
        />
        Transparent background
      </label>
      <JobFooter
        job={job.state()}
        onCancel={job.cancel}
        primary={{ label: "Download PNG", onStart: save }}
      />
    </div>
  );
};
