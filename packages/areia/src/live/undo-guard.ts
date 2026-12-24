/**
 * A guard in front of `Y.UndoManager`: undo and redo take back a step only
 * while its place is as the step left it. When someone else has changed that
 * place since, taking the step back would mix their value with the old one,
 * so the whole step is dropped. A step only one author touched never is.
 */
import * as Y from "yjs";

import { filesOf } from "./doc.ts";
import { SEEN, insertedBy, written } from "./undo-manager.ts";
import type { Ranges } from "./undo-manager.ts";
import { checkArtboard } from "./validate.ts";

type Step = Y.UndoManager["undoStack"][number];

type Theirs = (item: Y.Item) => boolean;

interface Place {
  /** The step would change nothing. */
  readonly empty: boolean;
  /** The texts it changes back. */
  readonly texts: ReadonlySet<unknown>;
  readonly wrote: Ranges;
}

/** Someone wrote between two parts of one thing the step wrote. */
const wroteInside = (item: Y.Item, added: ReadonlySet<Y.Item>, theirs: Theirs): boolean => {
  let next = item.right;
  let between = false;

  while (next && (next.deleted || theirs(next))) {
    between ||= theirs(next);
    next = next.right;
  }

  return between && next !== null && added.has(next);
};

/**
 * Someone removed the file the step's removed text was in, or wrote where it
 * would come back. Adds the text it comes back to.
 */
const takenPlace = (
  step: Step,
  item: Y.Item,
  added: ReadonlySet<Y.Item>,
  theirs: Theirs,
  texts: Set<unknown>,
): boolean => {
  const holder = item.parent instanceof Y.AbstractType ? item.parent._item : null;

  // Gone for good, unless an undo since restored the file as a copy.
  if (holder?.deleted && !Y.isDeleted(step.deletions, holder.id)) {
    return !holder.redone;
  }

  // List entries stand for themselves; text and map keys have neighbors.
  if (!(item.parent instanceof Y.Text) && item.parentSub === null) {
    return false;
  }

  texts.add(item.parent);

  return (["left", "right"] as const).some((side) => {
    let next = item[side];

    while (next && (next.deleted || added.has(next))) {
      next = next[side];
    }

    return next !== null && theirs(next);
  });
};

/**
 * Null when someone else changed the step's place: they removed what it
 * wrote, wrote inside it, or took the place of what it removed. `own` is the
 * author besides the step's clients.
 */
const placeOf = (tr: Y.Transaction, step: Step, own: number | null): Place | null => {
  // SAFETY: every step of an `undoManager` gets this entry when it is added.
  const seen = step.meta.get(SEEN) as ReadonlyMap<number, number>;
  const authors = new Set(step.insertions.clients.keys()).add(own ?? -1);

  const theirs = ({ deleted, id }: Y.Item): boolean =>
    !deleted && !authors.has(id.client) && id.clock >= (seen.get(id.client) ?? 0);

  const { added, wrote } = insertedBy(tr, step);
  const removed: Y.Item[] = [];
  const texts = new Set<unknown>();

  Y.iterateDeletedStructs(tr, step.deletions, (struct) => {
    if (struct instanceof Y.Item && !Y.isDeleted(step.insertions, struct.id)) {
      removed.push(struct);
    }
  });

  for (const item of added) {
    if (item.parent instanceof Y.Text) {
      texts.add(item.parent);
    }

    if (item.deleted || (item.parent instanceof Y.Text && wroteInside(item, added, theirs))) {
      return null;
    }
  }

  if (removed.some((item) => takenPlace(step, item, added, theirs, texts))) {
    return null;
  }

  return { empty: added.size === 0 && removed.length === 0, texts, wrote };
};

const parses = ([path, text]: readonly [string, Y.Text]): boolean => {
  try {
    checkArtboard(path, text.toString());

    return true;
  } catch {
    return false;
  }
};

/** `left`: someone else changed the step's place, so it was dropped. */
export type StepResult = "done" | "left" | "none";

export const takeBack = (
  manager: Y.UndoManager,
  direction: "redo" | "undo",
  own: number | null,
): StepResult => {
  const [stack, other, reverse] =
    direction === "undo"
      ? ([manager.undoStack, manager.redoStack, "redo"] as const)
      : ([manager.redoStack, manager.undoStack, "undo"] as const);

  const prepare = (step: Y.UndoManager["undoStack"][number]) => {
    const place = manager.doc.transact((tr) => placeOf(tr, step, own));

    if (place) {
      written.set(manager, place.wrote);
    }

    return place;
  };

  for (let step = stack.at(-1); step !== undefined; step = stack.at(-1)) {
    const place = prepare(step);

    if (place === null) {
      stack.pop();
      manager.stopCapturing();

      return "left";
    }

    // Yjs would go on to the step below, past the check above.
    if (place.empty) {
      stack.pop();
      continue;
    }

    const sound = [...filesOf(manager.doc)].filter(
      (file) => place.texts.has(file[1]) && parses(file),
    );

    manager[direction]();

    if (sound.every(parses)) {
      return "done";
    }

    // Their edits around the step leave a file that would not parse without
    // it: put the step's text back and drop it.
    const restored = other.at(-1);

    if (restored) {
      prepare(restored);
      manager[reverse]();
      stack.pop();
    }

    return "left";
  }

  return "none";
};
