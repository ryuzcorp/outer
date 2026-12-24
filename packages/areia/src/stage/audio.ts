import { AreiaError } from "../runtime/error.ts";
import { clipEnd, clipNumber, clipOffset } from "./clips.ts";

/** One timeline track, times absolute in milliseconds. */
export interface AudioTrack {
  readonly src: string;
  /** Absolute start. */
  readonly start: number;
  /** Absolute length; `undefined` plays to the composition end. */
  readonly duration: number | undefined;
  /** Start offset inside the source file. */
  readonly offset: number;
  /** Linear gain from 0 (silent) to 1 (full). */
  readonly volume: number;
  readonly fadeIn: number;
  readonly fadeOut: number;
}

const numberAttribute = (element: Element, name: string, src: string): number => {
  const value = clipNumber(element, name);

  if (value === undefined || value < 0) {
    throw new AreiaError(
      "VALUE_INVALID",
      `audio "${src}" has an invalid ${name}: ${element.getAttribute(name) ?? "missing"}`,
    );
  }

  return value;
};

/**
 * Every inert `<audio>` under `root`, with local starts shifted out through
 * enclosing clips and cut off at the earliest enclosing end. Tracks ending
 * before they start are dropped.
 */
export const readAudio = (root: Element): AudioTrack[] => {
  const tracks: AudioTrack[] = [];

  for (const found of root.querySelectorAll("[data-areia-audio]")) {
    // SAFETY: Clip and Audio render HTML elements.
    const element = found as HTMLElement;
    const src = element.getAttribute("src") ?? "";
    const start = numberAttribute(element, "data-start", src);
    const rawDuration = element.dataset.duration;

    const duration =
      rawDuration === undefined ? undefined : numberAttribute(element, "data-duration", src);

    const absolute = start + clipOffset(element);
    const end = clipEnd(element, start, duration);

    if (end !== undefined && end <= absolute) {
      continue;
    }

    const length = end === undefined ? undefined : end - absolute;
    const longest = length ?? Infinity;
    tracks.push({
      duration: length,
      fadeIn: Math.min(numberAttribute(element, "data-fade-in", src), longest),
      fadeOut: Math.min(numberAttribute(element, "data-fade-out", src), longest),
      offset: numberAttribute(element, "data-offset", src),
      src,
      start: absolute,
      volume: numberAttribute(element, "data-volume", src),
    });
  }

  return tracks;
};
