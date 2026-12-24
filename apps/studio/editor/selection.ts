import { filesOf } from "areia/live";
import { SOURCE_ATTRIBUTE } from "areia/project";
import type { ProjectFiles } from "areia/project";
import type { SourceElement } from "areia/source";
import * as Y from "yjs";

/**
 * A place in a file that survives editing: the `<` of an element, held by
 * the character itself rather than by its offset. Every change to the text,
 * the person's own, someone else's or an undo, moves the offset it stands
 * for; once the character is gone the place is gone too, never another
 * element that now sits at the same offset.
 */
export interface Anchor {
  readonly file: string;
  /** Sticks to the character from its left side. */
  readonly head: Y.RelativePosition;
  /** Sticks to the same character from its right side. */
  readonly tail: Y.RelativePosition;
}

export const anchorAt = (doc: Y.Doc, file: string, start: number): Anchor | null => {
  const text = filesOf(doc).get(file);

  if (text === undefined || start < 0 || start >= text.length) {
    return null;
  }

  return {
    file,
    head: Y.createRelativePositionFromTypeIndex(text, start, 0),
    tail: Y.createRelativePositionFromTypeIndex(text, start + 1, -1),
  };
};

/** Where the anchored character is now; null once it has been deleted. */
export const offsetOf = (doc: Y.Doc, anchor: Anchor): number | null => {
  const text = filesOf(doc).get(anchor.file);
  const head = Y.createAbsolutePositionFromRelativePosition(anchor.head, doc);
  const tail = Y.createAbsolutePositionFromRelativePosition(anchor.tail, doc);

  // Both sides of a deleted character collapse onto one offset.
  return head && tail && head.type === text && tail.index === head.index + 1 ? head.index : null;
};

/** The selected element, and which of its copies on the canvas. */
export interface Selection {
  readonly at: Anchor;
  /** Which copy on the canvas, when the source renders several. */
  readonly copy: number;
}

/** The sources a selection is read against. */
export interface SelectableProject {
  readonly files: ProjectFiles;
  /** What the canvas shows: the same text, or the last that compiled. */
  readonly shown: ProjectFiles;
  readonly outline: readonly {
    readonly file: string;
    readonly elements: readonly SourceElement[];
  }[];
}

export interface SelectedElement {
  readonly copy: number;
  readonly file: string;
  readonly source: SourceElement;
}

/**
 * The element starting at `start`. Null while its file does not compile: the
 * canvas then shows an older build, whose elements are not these.
 */
export const elementAt = (
  project: SelectableProject,
  file: string,
  start: number,
): SourceElement | null => {
  if (project.files.get(file) !== project.shown.get(file)) {
    return null;
  }

  const elements = project.outline.find((entry) => entry.file === file)?.elements;

  return elements?.find((entry) => entry.start === start) ?? null;
};

export const markOf = (file: string, { start }: { start: number }): string =>
  `[${SOURCE_ATTRIBUTE}="${CSS.escape(file)}:${start}"]`;
