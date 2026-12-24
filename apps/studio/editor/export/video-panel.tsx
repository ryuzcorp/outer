/** The selected artboard's timeline as an MP4. */

import * as stylex from "@stylexjs/stylex";
import { frameCount } from "areia";
import type { ProjectFiles } from "areia/project";
import { atom } from "ilha";

import { download, evenSize, fileName } from "./files.ts";
import type { Quality } from "./files.ts";
import type { ExportSource } from "./frame.ts";
import { JobFooter } from "./job-footer.tsx";
import { useJob } from "./job.ts";
import { Preview } from "./preview.tsx";
import { styles } from "./styles.ts";
import { renderVideo } from "./video.ts";

export const VideoPanel = ({
  files,
  onBusy,
  source,
  time,
}: {
  readonly files: ProjectFiles;
  readonly onBusy: (busy: boolean) => void;
  readonly source: ExportSource;
  readonly time: number;
}) => {
  const frameRate = atom(30);
  const quality = atom<Quality>("balanced");
  const job = useJob(onBusy, true);
  const board = source.artboard;
  const { duration } = board;

  const save = (): void => {
    if (duration === undefined) {
      return;
    }

    const name = fileName(board.name, "mp4");

    void job.run(async ({ progress, signal }) => {
      const blob = await renderVideo(source, {
        duration,
        files,
        frameRate: frameRate(),
        onFrame: progress,
        quality: quality(),
        signal,
      });

      download(blob, name);

      return { message: `Saved ${name}.` };
    });
  };

  if (duration === undefined) {
    return (
      <p {...stylex.attrs(styles.note)} data-export-video="">
        {board.name} has no timeline. Select an artboard that has one to make a video.
      </p>
    );
  }

  const frames = frameCount({ duration, frameRate: frameRate() });

  return (
    <div {...stylex.attrs(styles.panel)} data-export-video="">
      <Preview full={false} ms={time} source={source} transparent={false} />
      <p {...stylex.attrs(styles.note)}>
        {`${board.name}: ${(duration / 1000).toFixed(1)} s, ${String(frames)} frames, ${String(evenSize(Math.round(board.width)))} × ${String(evenSize(Math.round(board.height)))}`}
      </p>
      <label {...stylex.attrs(styles.field)}>
        Frames per second
        <select
          {...stylex.attrs(styles.select)}
          name="frameRate"
          onchange={(event) => frameRate.set(Number(event.currentTarget.value))}
          value={String(frameRate())}
        >
          <option value="30">30</option>
          <option value="60">60</option>
        </select>
      </label>
      <label {...stylex.attrs(styles.field)}>
        Quality
        <select
          {...stylex.attrs(styles.select)}
          name="quality"
          onchange={(event) => {
            // SAFETY: the three options below are the three qualities.
            quality.set(event.currentTarget.value as Quality);
          }}
          value={quality()}
        >
          <option value="small">Small file</option>
          <option value="balanced">Balanced</option>
          <option value="sharp">Sharp</option>
        </select>
      </label>
      <JobFooter
        job={job.state()}
        onCancel={job.cancel}
        primary={{ label: "Download MP4", onStart: save }}
      />
    </div>
  );
};
