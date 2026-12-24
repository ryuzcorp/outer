import type { Component } from "ilha/renderer";

import { AreiaError } from "./error.ts";

export interface Size {
  readonly width: number;
  readonly height: number;
}

export interface Composition extends Size {
  readonly name: string;
  readonly frameRate: number;
  /** Milliseconds, the unit CSS animations use. Frames exist only on export. */
  readonly duration: number;
  /** An ordinary Ilha component. The website hydrates this same function. */
  readonly view: Component;
}

/** What a website shows for a file's default export. */
export const viewOf = (entry: Component | Composition): Component =>
  "view" in entry ? entry.view : entry;

const requirePositive = (label: string, value: number): void => {
  if (!Number.isFinite(value) || value <= 0) {
    throw new AreiaError("COMPOSITION_INVALID", `${label} must be a positive number, got ${value}`);
  }
};

/** Video encoders subsample chroma 2x2, so both sides must be even. */
const requireEven = (label: string, value: number): void => {
  requirePositive(label, value);

  if (!Number.isSafeInteger(value) || value % 2 !== 0) {
    throw new AreiaError(
      "COMPOSITION_INVALID",
      `${label} must be an even whole number, got ${value}`,
    );
  }
};

/** Image and video export need even dimensions for the video encoders. */
export const assertExportSize = (width: number, height: number): void => {
  requireEven("width", width);
  requireEven("height", height);
};

export const composition = (spec: Composition): Composition => {
  if (spec.name.length === 0) {
    throw new AreiaError("COMPOSITION_INVALID", "name must not be empty");
  }

  requireEven("width", spec.width);
  requireEven("height", spec.height);
  requirePositive("frameRate", spec.frameRate);
  requirePositive("duration", spec.duration);

  return spec;
};

export const frameCount = ({
  duration,
  frameRate,
}: Pick<Composition, "duration" | "frameRate">): number =>
  Math.max(1, Math.round((duration * frameRate) / 1000));

/** Start time of `frame` in milliseconds. */
export const frameTime = ({ frameRate }: Pick<Composition, "frameRate">, frame: number): number =>
  (frame * 1000) / frameRate;
