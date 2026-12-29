/**
 * Edits shaped so two authors' changes merge into something one of them
 * wrote. A change inside a literal, attribute value or element text is written
 * as the whole value replaced, so two changes of one value always remove the
 * same characters and the room can tell. Typing into an element's text stays
 * an insertion, so two people typing at different places both keep their
 * words.
 */
import { valuesIn } from "./merge.ts";
import type { Value } from "./merge.ts";
import type { TextEdit } from "./types.ts";

export const isCode = (file: string): boolean => /\.[cm]?[jt]sx?$/u.test(file);

const holds = ({ end, prose, quoted, start }: Value, edit: TextEdit): boolean => {
  if (edit.end > edit.start) {
    return start <= edit.start && edit.end <= end;
  }

  if (prose) {
    return false;
  }

  const inside = start < edit.start && edit.start < end;

  // At the edge of a bare value, only text that continues its token changes
  // it: `, opacity: 1` after a `0` is another property.
  return quoted
    ? inside
    : inside ||
        (edit.start === end && /^[\w.$]/u.test(edit.insert)) ||
        (edit.start === start && /[\w.$-]$/u.test(edit.insert));
};

/** The insertion or removal one character earlier or later, with the same result. */
const slid = (
  text: string,
  { end, file, insert, start }: TextEdit,
  step: -1 | 1,
): TextEdit | null => {
  const removing = insert === "";
  const lines = removing ? text.slice(start, end) : insert;
  const after = removing ? end : start;
  const shared = step < 0 ? start - 1 : after;

  if (shared < 0 || text[shared] !== (step < 0 ? lines.at(-1) : lines[0])) {
    return null;
  }

  const turned =
    step < 0 ? insert.slice(-1) + insert.slice(0, -1) : insert.slice(1) + insert.slice(0, 1);

  return { end: end + step, file, insert: turned, start: start + step };
};

/**
 * An insertion or removal that could sit at several places with the same
 * result, slid onto whole lines: an element or style entry then never starts
 * at the previous one's closing bracket, so two people editing side by side
 * cannot split each other's tags.
 */
const onLines = (text: string, edit: TextEdit, low: number, high: number): TextEdit => {
  if (edit.insert !== "" && edit.end !== edit.start) {
    return edit;
  }

  for (const step of [-1, 1] as const) {
    for (let moved: TextEdit | null = edit; moved !== null; moved = slid(text, moved, step)) {
      // Another change owns past the fence: sliding across it would land
      // one change's text inside the other's.
      if (moved.start < low || moved.end > high) {
        break;
      }

      const lines = moved.insert === "" ? text.slice(moved.start, moved.end) : moved.insert;

      if ((moved.start === 0 || text[moved.start - 1] === "\n") && lines.endsWith("\n")) {
        return moved;
      }
    }
  }

  return edit;
};

/**
 * `edits` of one file as they merge safely: each change inside a value widened
 * to the whole value, the others on whole lines where they can be.
 */
export const wholeValues = (
  file: string,
  text: string,
  edits: readonly TextEdit[],
): readonly TextEdit[] => {
  const values = isCode(file) ? valuesIn(text) : null;

  if (values === null) {
    return edits;
  }

  const widened = new Map<Value, TextEdit[]>();
  const kept: TextEdit[] = [];
  const ordered = [...edits].toSorted((a, b) => a.start - b.start || a.end - b.end);

  for (const edit of edits) {
    const at = ordered.indexOf(edit);
    // The neighboring changes fence this one in: nothing it becomes may
    // reach over them.
    const low = at <= 0 ? 0 : (ordered[at - 1]?.end ?? 0);

    const high =
      at === -1 || at >= ordered.length - 1 ? text.length : (ordered[at + 1]?.start ?? text.length);

    const [inside] = values
      .filter((value) => holds(value, edit))
      .toSorted((a, b) => a.end - a.start - (b.end - b.start));

    if (inside && inside.start >= low && inside.end <= high) {
      widened.set(inside, [...(widened.get(inside) ?? []), edit]);
    } else {
      kept.push(onLines(text, edit, low, high));
    }
  }

  for (const [{ end, start }, inside] of widened) {
    let insert = text.slice(start, end);

    for (const edit of inside.toSorted((a, b) => b.start - a.start)) {
      insert = insert.slice(0, edit.start - start) + edit.insert + insert.slice(edit.end - start);
    }

    kept.push({ end, file, insert, start });
  }

  return kept;
};
