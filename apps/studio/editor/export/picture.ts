/** An artboard as a PNG. */

import { openExportFrame } from "./frame.ts";
import type { ExportSource } from "./frame.ts";

export interface PictureOptions {
  /** Exact time in ms; null draws once every entrance has played. */
  readonly ms: number | null;
  readonly scale: number;
  /** Grow to the height of the content. */
  readonly full: boolean;
  readonly transparent: boolean;
  readonly signal: AbortSignal;
}

export const renderPicture = async (
  source: ExportSource,
  { signal, ...request }: PictureOptions,
): Promise<Blob> => {
  const frame = await openExportFrame(source, request.ms ?? 0, signal);

  try {
    const bitmap = await frame.render(request);
    const canvas = new OffscreenCanvas(bitmap.width, bitmap.height);
    canvas.getContext("bitmaprenderer")?.transferFromImageBitmap(bitmap);

    return await canvas.convertToBlob({ type: "image/png" });
  } finally {
    frame.dispose();
  }
};
