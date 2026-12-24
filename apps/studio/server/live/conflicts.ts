/**
 * Two authors writing the same place at once would leave both texts in the
 * file, glued into a value neither wrote. The room is the one authority, so it
 * cleans up after the update that arrives second: the arriving author's value
 * stays whole and the other's goes. Authors widen every change inside a value
 * to the whole value (`wholeValues`), so two changes of one value always remove
 * the same characters, and the state vector an update carries says which text
 * its author had not seen.
 */
import { FILES_MAP, faultsIn, isCode, leftoversIn, valuesIn } from "areia/live";
import * as Y from "yjs";

/** What the author of a client update had seen when they made it. */
export interface Authorship {
  /** Their state vector, decoded. */
  readonly since: ReadonlyMap<number, number>;
  /** An undo or redo: it puts earlier text back. */
  readonly restores: boolean;
}

type Ids = ReturnType<typeof Y.createDeleteSet>;

/** What an update is merged against, taken before it applies. */
export interface Before extends Authorship {
  /** Every client's clock before the update. */
  readonly state: ReadonlyMap<number, number>;
  /** Deleted before the update. */
  readonly gone: Ids;
  /** Deleted by the update. */
  readonly removed: Ids;
  /** Each code file's text before the update. */
  readonly texts: ReadonlyMap<Y.Text, string>;
}

const clockOf = (vector: ReadonlyMap<number, number>, client: number): number =>
  vector.get(client) ?? 0;

const isDeleted = (ids: Ids, id: Y.ID | null): boolean => id !== null && Y.isDeleted(ids, id);

const isGone = (doc: Y.Doc, { client, clock }: Y.ID): boolean => {
  const structs = doc.store.clients.get(client) ?? [];

  return (
    clock < Y.getState(doc.store, client) &&
    structs[Y.findIndexSS(structs, clock)]?.deleted === true
  );
};

/** Whether the update deletes anything someone else deleted already. */
const deletesGone = (doc: Y.Doc, removed: Ids): boolean =>
  [...removed.clients].some(([client, ranges]) => {
    const structs = doc.store.clients.get(client) ?? [];
    const state = Y.getState(doc.store, client);

    return ranges.some(({ clock, len }) => {
      for (let at = clock; at < Math.min(clock + len, state);) {
        const struct = structs[Y.findIndexSS(structs, at)];

        if (!struct || struct.deleted) {
          return true;
        }

        at = struct.id.clock + struct.length;
      }

      return false;
    });
  });

/** Null when nothing the update touches was changed behind its author's back. */
export const beforeUpdate = (
  doc: Y.Doc,
  update: Uint8Array,
  authorship: Authorship,
): Before | null => {
  const state = Y.decodeStateVector(Y.encodeStateVector(doc));
  const { ds: removed, structs } = Y.decodeUpdate(update);
  const unseen = [...state].some(([client, clock]) => clockOf(authorship.since, client) < clock);

  // An insertion goes in front of text its author still sees, so one in front
  // of deleted text missed the deletion. Deletions move no state vector.
  const missed =
    !authorship.restores &&
    structs.some(
      (struct) =>
        struct instanceof Y.Item && struct.rightOrigin !== null && isGone(doc, struct.rightOrigin),
    );

  if (!unseen && !missed && !deletesGone(doc, removed)) {
    return null;
  }

  const texts = new Map(
    [...doc.getMap(FILES_MAP)].flatMap(([path, text]) =>
      isCode(path) && text instanceof Y.Text ? [[text, text.toString()] as const] : [],
    ),
  );

  const gone = Y.createDeleteSetFromStructStore(doc.store);

  return { ...authorship, gone, removed, state, texts };
};

/** The first clock after `clock` where a deleted run starts or ends. */
const edgeAfter = (ids: Ids, client: number, clock: number): number => {
  const range = ids.clients.get(client)?.find((one) => one.clock + one.len > clock);

  if (!range) {
    return Number.POSITIVE_INFINITY;
  }

  return range.clock > clock ? range.clock : range.clock + range.len;
};

/**
 * The items of one text, split so one side wrote each whole and it was deleted
 * whole or not at all: Yjs merges neighboring tombstones.
 */
const itemsOf = (tr: Y.Transaction, text: Y.Text, before: Before): Y.Item[] => {
  const items: Y.Item[] = [];

  for (let item = text._start; item !== null; item = item.right) {
    const { client, clock } = item.id;

    const bound = Math.min(
      ...[clockOf(before.since, client), clockOf(before.state, client)].filter((at) => at > clock),
      edgeAfter(before.gone, client, clock),
      edgeAfter(before.removed, client, clock),
    );

    if (bound < clock + item.length) {
      Y.getItemCleanStart(tr, Y.createID(client, bound));
    }

    items.push(item);
  }

  return items;
};

/** Written by the update. */
const isNew = ({ id }: Y.Item, { state }: Before): boolean => id.clock >= clockOf(state, id.client);

/** Written by someone else while the author was writing. */
const isUnseen = (item: Y.Item, before: Before): boolean =>
  !isNew(item, before) && item.id.clock >= clockOf(before.since, item.id.client);

interface Span {
  readonly start: number;
  readonly end: number;
}

/** Every item still in the text, with where it stands. */
const standing = (items: readonly Y.Item[]): (Span & { readonly item: Y.Item })[] => {
  let at = 0;

  return items.flatMap((item) => {
    if (item.deleted) {
      return [];
    }

    const start = at;
    at += item.length;

    return [{ end: at, item, start }];
  });
};

const within = (span: Span, { end, start }: Span): boolean =>
  start <= span.start && span.end <= end;

/** Whether an item can be a value put back: never a line or its indentation. */
const valueSized = ({ content }: Y.Item): boolean =>
  content instanceof Y.ContentString &&
  !content.str.includes("\n") &&
  content.str === content.str.trimStart();

interface Spot {
  /** Some of it was removed by both authors. */
  both: boolean;
  /** Values the arriving author had not seen. */
  unseen: Y.Item[];
  /** Values the arriving author wrote next to removed text. */
  mine: Y.Item[];
}

/**
 * Where both authors removed the same characters, both replaced the same value,
 * or one removed the place it was in. Between the nearest characters the
 * arriving author knew, a value it had not seen is the other replacement, and
 * it goes. Where there is none, the other side removed the place, and what the
 * arriving author wrote there goes instead, as it does for an undo, which never
 * replaces what someone wrote meanwhile.
 */
const contested = (items: readonly Y.Item[], text: Y.Text, before: Before): Set<Y.Item> => {
  const { gone, removed, restores, texts } = before;
  const values = valuesIn(texts.get(text) ?? "") ?? [];
  const found = new Set<Y.Item>();
  let spot: Spot = { both: false, mine: [], unseen: [] };
  /** Where the walk stands in the text as it was before the update. */
  let at = 0;

  const close = (): void => {
    if (spot.both) {
      for (const item of spot.unseen.length > 0 && !restores ? spot.unseen : spot.mine) {
        found.add(item);
      }
    }

    spot = { both: false, mine: [], unseen: [] };
  };

  for (const item of items) {
    const fresh = isNew(item, before);
    const start = at;
    at += fresh || isDeleted(gone, item.id) ? 0 : item.length;

    if (item.deleted) {
      spot.both ||= isDeleted(removed, item.id) && isDeleted(gone, item.id);
    } else if (fresh && valueSized(item)) {
      if (isDeleted(gone, item.origin) || isDeleted(gone, item.rightOrigin)) {
        spot.mine.push(item);
      }
    } else if (
      isUnseen(item, before) &&
      values.some((value) => within({ end: start + item.length, start }, value))
    ) {
      spot.unseen.push(item);
    } else {
      // Anything else still standing ends the spot.
      close();
    }
  }

  close();

  return found;
};

/**
 * Text the other author wrote inside what the arriving one removed, and text
 * the arriving author typed between two characters the other had removed.
 */
const orphaned = (item: Y.Item, before: Before): boolean => {
  const { gone, removed, restores } = before;
  const { origin, rightOrigin } = item;

  if (isUnseen(item, before)) {
    return isDeleted(removed, origin) && isDeleted(removed, rightOrigin);
  }

  return (
    !restores &&
    isNew(item, before) &&
    isDeleted(gone, origin) &&
    isDeleted(gone, rightOrigin) &&
    !isDeleted(removed, rightOrigin)
  );
};

/**
 * A number, color or other fixed value is always written whole, so one that
 * holds two writers' text is two values glued together. So is an element's
 * text with nothing in it that both had seen: each wrote all of it. The later
 * writer's stays; an undo counts as earlier than anything its author had not
 * seen.
 */
const gluedValues = (items: readonly Y.Item[], source: string, before: Before): Y.Item[] => {
  const written = standing(items).filter(
    ({ item }) => isNew(item, before) || isUnseen(item, before),
  );

  return (valuesIn(source) ?? []).flatMap((value) => {
    const inside = written.filter((part) => within(part, value));
    const mine = inside.filter(({ item }) => isNew(item, before));
    const theirs = inside.filter(({ item }) => !isNew(item, before));
    const length = inside.reduce((sum, { item }) => sum + item.length, 0);

    // Text someone added to keeps merging, and so does text put back whole.
    if (value.prose && (theirs.length === 0 || length < value.end - value.start)) {
      return [];
    }

    let kept = mine;

    if (before.restores) {
      // One undo can hold both halves of values that were glued on screen.
      kept = theirs.length > 0 ? theirs : mine.slice(-1);
    }

    return kept.length === 0
      ? []
      : inside.filter((part) => !kept.includes(part)).map(({ item }) => item);
  });
};

const keepOneWriter = (tr: Y.Transaction, text: Y.Text, before: Before): void => {
  const items = itemsOf(tr, text, before);
  const losing = contested(items, text, before);

  for (const item of items) {
    if (orphaned(item, before)) {
      losing.add(item);
    }
  }

  for (const item of losing) {
    if (!item.deleted) {
      item.delete(tr);
    }
  }

  for (const item of gluedValues(itemsOf(tr, text, before), text.toString(), before)) {
    item.delete(tr);
  }
};

const touches = (spans: readonly Span[], { end, start }: Span): boolean =>
  spans.some((span) => span.start < end && start < span.end);

/** Cut what both authors added alike, keeping the arriving author's. */
const removeLeftovers = (tr: Y.Transaction, text: Y.Text, before: Before): void => {
  const parts = standing(itemsOf(tr, text, before));
  const unseen = parts.filter(({ item }) => isUnseen(item, before));
  const added = parts.filter(({ item }) => isNew(item, before));

  const cuts = leftoversIn(text.toString(), {
    fresh: (part) => touches(unseen, part) || touches(added, part),
    rank: (part) => {
      // What an undo puts back gives way to anything written since.
      if (before.restores && touches(added, part)) {
        return 2;
      }

      return touches(unseen, part) ? 1 : 0;
    },
  });

  for (const { end, insert, start } of cuts) {
    text.delete(start, end - start);
    text.insert(start, insert);
  }
};

/**
 * Settle the files an update changed. Answers false when one cannot be put
 * together into a file as sound as before, so the update has to be left out.
 */
export const settle = (doc: Y.Doc, changed: ReadonlyMap<string, Y.Text>, before: Before): boolean =>
  doc.transact((tr) => {
    let whole = true;

    for (const [file, text] of changed) {
      if (!isCode(file)) {
        continue;
      }

      keepOneWriter(tr, text, before);
      removeLeftovers(tr, text, before);

      const known = new Set(faultsIn(before.texts.get(text) ?? ""));
      whole &&= faultsIn(text.toString()).every((fault) => known.has(fault));
    }

    return whole;
  });
