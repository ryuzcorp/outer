export { readTracks, writeTiming } from "./tracks.ts";

export type { Timing, Track } from "./tracks.ts";

export { readTimed } from "./timed.ts";

export type { TimedElement, TimedImport, TimedSource } from "./timed.ts";

export { readElements } from "./elements.ts";

export type { SourceElement } from "./elements.ts";

export {
  AUDIO_PROPS,
  displayMediaName,
  insertMedia,
  mediaKind,
  mediaName,
  mediaSpecifier,
  readAlt,
  readAudioProps,
  replaceMedia,
  writeAlt,
  writeAudioProp,
} from "./media.ts";

export type { AudioProp, MediaKind } from "./media.ts";

export { readStyle, writeStyle } from "./style.ts";

export type { StyleValue } from "./style.ts";

export type { SourceChange, SourceEdit } from "./splice.ts";

export { findText, writeText } from "./text.ts";

export type { TextSource } from "./text.ts";

export {
  duplicateElement,
  insertElement,
  moveElement,
  readLayers,
  removeElement,
} from "./structure.ts";

export type { ElementKind, Layer, Place, StructureEdit } from "./structure.ts";

export { animate, setStyles } from "./styling.ts";

export type { AnimationPreset } from "./styling.ts";

export type { EditOptions } from "./sheet.ts";

export { newArtboardSource } from "./artboard.ts";

export type { ArtboardKind } from "./artboard.ts";

export { copyElement, pasteElement } from "./clipboard.ts";

export type { Clipping } from "./clipboard.ts";

export { readRendered } from "./render.ts";

export type { Rendered } from "./render.ts";
