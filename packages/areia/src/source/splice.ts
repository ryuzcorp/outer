/**
 * Every source edit is a list of splices, so the bytes outside them stay as
 * they were: indentation, quotes, comments and line endings included.
 */
import type { Span } from "oxc-parser";

export interface Splice {
  readonly start: number;
  readonly end: number;
  readonly text: string;
  /** An offset into `text` whose final position the caller wants back. */
  readonly mark?: number;
}

export interface Spliced {
  readonly source: string;
  /** Where the marked offset landed, or null without a mark. */
  readonly marked: number | null;
  /** Where a position of the old source is now. */
  readonly at: (position: number) => number;
}

/** Apply splices that do not overlap; offsets all refer to `source`. */
export const splice = (source: string, splices: readonly Splice[]): Spliced => {
  const ordered = splices.toSorted((a, b) => a.start - b.start || a.end - b.end);
  let result = "";
  let cursor = 0;
  let marked: number | null = null;

  for (const { end, mark, start, text } of ordered) {
    if (start < cursor) {
      throw new Error("source edits overlap");
    }

    result += source.slice(cursor, start);

    if (mark !== undefined) {
      marked = result.length + mark;
    }

    result += text;
    cursor = end;
  }

  return {
    at: (position) =>
      ordered
        .filter(({ end }) => end <= position)
        .reduce((sum, { end, start, text }) => sum + text.length - (end - start), position),
    marked,
    source: result + source.slice(cursor),
  };
};

export const newlineOf = (source: string): string => (source.includes("\r\n") ? "\r\n" : "\n");

export const lineStartOf = (source: string, position: number): number =>
  position === 0 ? 0 : source.lastIndexOf("\n", position - 1) + 1;

/** The index after the line break that ends the line of `position`. */
const nextLineOf = (source: string, position: number): number => {
  const at = source.indexOf("\n", position);

  return at === -1 ? source.length : at + 1;
};

/** The leading whitespace of the line holding `position`. */
export const indentOf = (source: string, position: number): string => {
  const start = lineStartOf(source, position);

  return /^[ \t]*/u.exec(source.slice(start, position))?.[0] ?? "";
};

/** One level of indentation, as this file writes it. */
export const indentUnitOf = (source: string): string =>
  /^(?<unit>\t|[ ]+)(?=[^\s*])/mu.exec(source)?.groups?.["unit"] ?? "  ";

/** Nothing but indentation comes before `position` on its line. */
export const startsLine = (source: string, position: number): boolean =>
  /^[ \t]*$/u.test(source.slice(lineStartOf(source, position), position));

/** Nothing but whitespace comes after `position` on its line. */
export const endsLine = (source: string, position: number): boolean =>
  /^[ \t\r]*(?:\n|$)/u.test(source.slice(position, nextLineOf(source, position)));

/** Remove a span, and its whole lines when it has them to itself. */
export const removal = (source: string, { end, start }: Span): Splice =>
  startsLine(source, start) && endsLine(source, end)
    ? { end: nextLineOf(source, end), start: lineStartOf(source, start), text: "" }
    : { end, start, text: "" };

/** Remove one item of a comma list: an object property or an import name. */
export const listRemoval = (source: string, { end, start }: Span): Splice => {
  const comma = /^\s*,/u.exec(source.slice(end));
  const after = end + (comma?.[0].length ?? 0);

  if (startsLine(source, start) && endsLine(source, after)) {
    return removal(source, { end: after, start });
  }

  if (comma) {
    return {
      end: after + (/^[ \t]*/u.exec(source.slice(after))?.[0].length ?? 0),
      start,
      text: "",
    };
  }

  const before = /,[ \t]*$/u.exec(source.slice(0, start));

  return { end, start: before?.index ?? start, text: "" };
};

/** Remove a top-level statement without leaving two blank lines behind. */
export const statementRemoval = (source: string, span: Span): Splice => {
  const cut = removal(source, span);
  const blank = /\n(?<line>[ \t]*\r?\n)$/u.exec(source.slice(0, cut.start))?.groups?.["line"];

  if (cut.start !== 0 && blank === undefined) {
    return cut;
  }

  const after = /^[ \t]*\r?\n/u.exec(source.slice(cut.end));

  if (after) {
    return { ...cut, end: cut.end + after[0].length };
  }

  return cut.end === source.length && blank !== undefined
    ? { ...cut, start: cut.start - blank.length }
    : cut;
};

/**
 * Move the later lines of `span` from its indentation to `indent`. Lines
 * inside `verbatim` spans are string content and stay.
 */
export const reindent = (
  source: string,
  { end, start }: Span,
  indent: string,
  verbatim: readonly Span[],
): Splice[] => {
  const base = indentOf(source, start);
  const splices: Splice[] = [];

  if (base === indent) {
    return splices;
  }

  for (let line = nextLineOf(source, start); line < end; line = nextLineOf(source, line)) {
    const literal = verbatim.some((span) => span.start < line && line < span.end);

    if (!literal && source.startsWith(base, line) && !endsLine(source, line)) {
      splices.push({ end: line + base.length, start: line, text: indent });
    }
  }

  return splices;
};
