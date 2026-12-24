/** An artboard with a timeline as an MP4. */

import { AreiaError } from "areia/error";
import type { ProjectFiles } from "areia/project";
import { encodeVideo } from "areia/stage/export";

import { ExportError } from "./errors.ts";
import { evenSize, soundBytes, videoBitrate } from "./files.ts";
import type { Quality } from "./files.ts";
import { openExportFrame } from "./frame.ts";
import type { ExportSource } from "./frame.ts";

export interface VideoOptions {
  /** Milliseconds: the artboard's timeline. */
  readonly duration: number;
  readonly frameRate: number;
  readonly quality: Quality;
  /** Where the artboard's sounds are read from. */
  readonly files: ProjectFiles;
  readonly signal: AbortSignal;
  readonly onFrame: (done: number, total: number) => void;
}

/** The encoder's refusals, with what to do about them. */
const refusal = (error: AreiaError): string => {
  if (error.code === "RENDER_FAILED") {
    return "A sound in this artboard could not be read. Use an MP3, M4A or WAV file.";
  }

  const said = error.message.charAt(0).toUpperCase() + error.message.slice(1);

  // Something about the artboard itself, which another browser would not mend.
  if (error.code === "VALUE_INVALID") {
    return `${said}.`;
  }

  return `${said}. Use a recent Chrome or Edge on a computer.`;
};

export const renderVideo = async (
  source: ExportSource,
  { duration, files, frameRate, onFrame, quality, signal }: VideoOptions,
): Promise<Blob> => {
  const frame = await openExportFrame(source, 0, signal);

  try {
    const tracks = await frame.sounds();
    const width = evenSize(Math.round(source.artboard.width));
    const height = evenSize(Math.round(source.artboard.height));

    return await encodeVideo({
      bitrate: videoBitrate(width, height, frameRate, quality),
      draw: (ms) => frame.render({ full: false, ms, scale: 1, transparent: false }),
      duration,
      frameRate,
      height,
      onFrame,
      signal,
      sound: (src) => soundBytes(src, files),
      tracks,
      width,
    });
  } catch (error) {
    signal.throwIfAborted();

    if (error instanceof ExportError) {
      throw error;
    }

    throw new ExportError(
      error instanceof AreiaError
        ? refusal(error)
        : "The video could not be made. Try a smaller artboard or another browser.",
      { cause: error },
    );
  } finally {
    frame.dispose();
  }
};
