/** Names, sizes, sounds and downloads for exported files. */

import type { ProjectFiles } from "areia/project";

import { ExportError } from "./errors.ts";

/** Characters some system refuses in a file name. */
const UNSAFE = /[\p{Cc}\\/:*?"<>|]+/gu;

/** A file name from an artboard's name, safe on every desktop. */
export const fileName = (name: string, extension: string, suffix = ""): string => {
  const base = name
    .replaceAll(UNSAFE, " ")
    .replaceAll(/\s+/gu, " ")
    .slice(0, 100)
    // A leading dot hides the file, a trailing one is lost on Windows.
    .replaceAll(/^[\s.]+|[\s.]+$/gu, "");

  return `${base === "" ? "artboard" : base}${suffix}.${extension}`;
};

/** H.264 halves the colour resolution, so both sides of a video are even. */
export const evenSize = (size: number): number => Math.max(2, Math.floor(size / 2) * 2);

/** Bits per pixel of each frame, for the three quality steps. */
const BITS_PER_PIXEL = { balanced: 0.1, sharp: 0.2, small: 0.05 };

export type Quality = keyof typeof BITS_PER_PIXEL;

/** Target bits per second for a video of this size and rate. */
export const videoBitrate = (
  width: number,
  height: number,
  frameRate: number,
  quality: Quality,
): number => Math.max(250_000, Math.round(width * height * frameRate * BITS_PER_PIXEL[quality]));

/** The inline forms a sound may arrive in. */
const SOUND_URL = /^data:(?:audio\/[\w.+-]+|application\/octet-stream);base64,/u;

/**
 * The bytes of one sound. A frame runs project code and may name anything,
 * so only a file of the project or inline data is read: the editor never
 * fetches an address.
 */
export const soundBytes = (src: string, files: ProjectFiles): ArrayBuffer => {
  const content = files.get(src);

  if (content instanceof Uint8Array) {
    // Decoding takes the buffer, so it gets a copy.
    return new Uint8Array(content).buffer;
  }

  const prefix = SOUND_URL.exec(src)?.[0];

  if (prefix === undefined) {
    throw new ExportError(
      "This artboard plays a sound Studio will not fetch. Import the sound file in the component instead.",
    );
  }

  const binary = atob(src.slice(prefix.length));
  const bytes = new Uint8Array(binary.length);

  for (let index = 0; index < binary.length; index += 1) {
    bytes[index] = binary.codePointAt(index) ?? 0;
  }

  return bytes.buffer;
};

/** An Outer app address from a name: lowercase words joined by dashes. */
export const slugOf = (name: string): string =>
  name
    .normalize("NFKD")
    .replaceAll(/\p{Mn}/gu, "")
    .toLowerCase()
    .replaceAll(/[^a-z0-9]+/gu, "-")
    .slice(0, 48)
    .replaceAll(/^-+|-+$/gu, "");

/** Hand `blob` to the browser as a download called `name`. */
export const download = (blob: Blob, name: string): void => {
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = name;
  link.click();
  // The browser reads the file after the click returns.
  setTimeout(() => URL.revokeObjectURL(url), 60_000);
};
