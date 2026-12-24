/**
 * `Y.UndoManager` made exact. It deletes only the first piece of a copy an
 * earlier undo restored, and deletes it whole, however it was split or merged
 * since, so one person's own undo could drop or keep the wrong characters.
 */
import * as Y from "yjs";

/** Clock ranges by client. */
export type Ranges = ReturnType<typeof Y.createDeleteSet>;

/** What the document had seen when a step was made, as client to clock. */
export const SEEN = Symbol("seen");

/** What the step about to be taken back wrote, set just before. */
export const written = new WeakMap<Y.UndoManager, Ranges>();

export const undoManager = (doc: Y.Doc, origins: Set<unknown>): Y.UndoManager => {
  const manager: Y.UndoManager = new Y.UndoManager(doc, {
    // On the first item Yjs picks, delete exactly all the step wrote.
    deleteFilter: () => {
      const tr = doc._transaction;
      const ranges = written.get(manager);

      if (tr && ranges) {
        written.delete(manager);
        Y.iterateDeletedStructs(tr, ranges, (struct) => {
          if (struct instanceof Y.Item) {
            struct.delete(tr);
          }
        });
      }

      return true;
    },
    trackedOrigins: origins,
  });

  manager.on("stack-item-added", ({ stackItem }) => {
    stackItem.meta.set(SEEN, Y.decodeStateVector(Y.encodeStateVector(doc)));
  });

  return manager;
};

/** The items that stand now for some clocks: undo and redo restore copies. */
const standing = (tr: Y.Transaction, { client, clock }: Y.ID, length: number): Y.Item[] => {
  const items: Y.Item[] = [];

  for (let at = clock; at < clock + length;) {
    const item = Y.getItemCleanStart(tr, Y.createID(client, at));

    if (at + item.length > clock + length) {
      Y.getItemCleanStart(tr, Y.createID(client, clock + length));
    }

    at += item.length;
    items.push(...(item.redone ? standing(tr, item.redone, item.length) : [item]));
  }

  return items;
};

interface Inserted {
  readonly added: ReadonlySet<Y.Item>;
  readonly wrote: Ranges;
}

/** The text and keys a step wrote, as they stand now. */
export const insertedBy = (
  tr: Y.Transaction,
  step: Y.UndoManager["undoStack"][number],
): Inserted => {
  const added = new Set<Y.Item>();
  const wrote = Y.createDeleteSet();

  Y.iterateDeletedStructs(tr, step.insertions, (struct) => {
    if (struct instanceof Y.Item && !Y.isDeleted(step.deletions, struct.id)) {
      for (const item of standing(tr, struct.id, struct.length)) {
        added.add(item);
        const { client, clock } = item.id;
        wrote.clients.set(client, [
          ...(wrote.clients.get(client) ?? []),
          { clock, len: item.length },
        ]);
      }
    }
  });

  return { added, wrote: Y.mergeDeleteSets([wrote]) };
};
