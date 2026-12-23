import { SOURCE_ATTRIBUTE } from "areia/project";
import type { SourceElement } from "areia/source";

/** The file outlines selection resolves against. */
export interface SelectableFile {
  readonly file: string;
  readonly elements: readonly SourceElement[];
}

/**
 * A selected element, kept by its position in the file and not by its offset:
 * every edit moves offsets, but none of ours adds or removes elements.
 */
export interface Selection {
  readonly file: string;
  /** Position among the file's elements. */
  readonly index: number;
  /** Which copy on the canvas, when the source renders several. */
  readonly copy: number;
}

export interface SelectedElement {
  readonly file: string;
  readonly source: SourceElement;
}

export const markOf = (file: string, { start }: { start: number }): string =>
  `[${SOURCE_ATTRIBUTE}="${CSS.escape(file)}:${start}"]`;

export const resolveSelection = (
  outline: readonly SelectableFile[],
  selection: Selection | null,
): SelectedElement | null => {
  const source = outline.find(({ file }) => file === selection?.file)?.elements[
    selection?.index ?? -1
  ];

  return selection && source ? { file: selection.file, source } : null;
};
