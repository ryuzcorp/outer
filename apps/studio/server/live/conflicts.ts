/**
 * One rule for two writers at once: an update whose author had not seen
 * everything in the files it touches is left out whole when it removes or
 * writes into something already removed, or when it would leave a sound file
 * unsound. Otherwise Yjs merges it as it stands.
 *
 * An undo or redo writes where text was removed on purpose, so for one of
 * those the test is whether someone else has already put the same text back.
 */
import { FILES_MAP, faultsIn, isCode } from "areia/live";
import * as Y from "yjs";

/** What the author of a client update had seen when they made it. */
export interface Authorship {
  /** Their state vector, decoded. */
  readonly since: ReadonlyMap<number, number>;
  /** An undo or redo: it puts earlier text back. */
  readonly restores: boolean;
}

/** What an update is judged against, taken before it applies. */
export interface Before {
  readonly since: ReadonlyMap<number, number>;
  /** Every client's clock before the update. */
  readonly state: ReadonlyMap<number, number>;
  /** It removes, or writes into, text that is already removed. */
  readonly overlaps: boolean;
  /** Each code file's text before the update. */
  readonly texts: ReadonlyMap<Y.Text, string>;
}

/** The struct holding `id`, or undefined when the document has not seen it. */
const structAt = (doc: Y.Doc, { client, clock }: Y.ID): Y.Item | Y.GC | undefined => {
  const structs = doc.store.clients.get(client);

  return structs && clock < Y.getState(doc.store, client)
    ? structs[Y.findIndexSS(structs, clock)]
    : undefined;
};

/** Removed text of a file. */
const isGone = (struct: Y.Item | Y.GC | undefined): boolean =>
  struct instanceof Y.Item && struct.deleted && struct.parent instanceof Y.Text;

const deletesGone = (doc: Y.Doc, removed: ReturnType<typeof Y.createDeleteSet>): boolean =>
  [...removed.clients].some(([client, ranges]) =>
    ranges.some(({ clock, len }) => {
      for (let at = clock; at < clock + len;) {
        const struct = structAt(doc, Y.createID(client, at));

        if (!struct || isGone(struct)) {
          return isGone(struct);
        }

        at = struct.id.clock + struct.length;
      }

      return false;
    }),
  );

/**
 * Whether `copy`, text an undo or redo puts back, already stands put back by
 * someone the author had not seen. A copy is written in front of the removed
 * text it restores, which is its right origin.
 */
const alreadyBack = (
  doc: Y.Doc,
  { content, rightOrigin }: Y.Item,
  since: ReadonlyMap<number, number>,
): boolean => {
  if (rightOrigin === null || !(content instanceof Y.ContentString)) {
    return false;
  }

  const { client, clock } = rightOrigin;
  const end = clock + content.str.length;
  const last = structAt(doc, Y.createID(client, end - 1));

  // Back from the end of the removed text, across what the author cannot see.
  for (let item = last instanceof Y.Item ? last : null; item !== null; item = item.left) {
    const unseen = item.id.clock >= (since.get(item.id.client) ?? 0);

    if (!item.deleted && !unseen) {
      return false;
    }

    const { rightOrigin: origin } = item;

    if (!item.deleted && origin?.client === client && item.content instanceof Y.ContentString) {
      const from = Math.max(clock, origin.clock);
      const to = Math.min(end, origin.clock + item.length);

      if (
        from < to &&
        content.str.slice(from - clock, to - clock) ===
          item.content.str.slice(from - origin.clock, to - origin.clock)
      ) {
        return true;
      }
    }
  }

  return false;
};

/** Null when the author had seen all there is. */
export const beforeUpdate = (
  doc: Y.Doc,
  update: Uint8Array,
  { restores, since }: Authorship,
): Before | null => {
  const state = Y.decodeStateVector(Y.encodeStateVector(doc));
  const { ds, structs } = Y.decodeUpdate(update);

  // Text goes in front of the next character its author sees, so in front of
  // a removed one means they missed the removal. With the text behind it
  // removed too, by someone else or by this update replacing it, it lands
  // inside what was removed; else it only stands beside it. An undo puts
  // text back there.
  const overlaps =
    deletesGone(doc, ds) ||
    structs.some((struct) => {
      if (!(struct instanceof Y.Item)) {
        return false;
      }

      if (restores) {
        return alreadyBack(doc, struct, since);
      }

      const { origin, rightOrigin } = struct;

      return (
        origin !== null &&
        rightOrigin !== null &&
        isGone(structAt(doc, rightOrigin)) &&
        (Y.isDeleted(ds, origin) || isGone(structAt(doc, origin)))
      );
    });

  const unseen = [...state].some(([client, clock]) => (since.get(client) ?? 0) < clock);

  if (!overlaps && !unseen) {
    return null;
  }

  const texts = new Map(
    [...doc.getMap(FILES_MAP)].flatMap(([path, text]) =>
      isCode(path) && text instanceof Y.Text ? [[text, text.toString()] as const] : [],
    ),
  );

  return { overlaps, since, state, texts };
};

/** Whether someone else wrote in `text` after the author last saw it. */
const unseenIn = (text: Y.Text, { since, state }: Before): boolean => {
  for (let item = text._start; item !== null; item = item.right) {
    const { client, clock } = item.id;

    if (clock >= (since.get(client) ?? 0) && clock < (state.get(client) ?? 0)) {
      return true;
    }
  }

  return false;
};

/** Whether the update, now applied to the `changed` texts, has to be taken back. */
export const leftOut = (changed: readonly Y.Text[], before: Before): boolean =>
  changed.length > 0 &&
  (before.overlaps ||
    changed.some(
      (text) =>
        unseenIn(text, before) &&
        faultsIn(before.texts.get(text) ?? "").length === 0 &&
        faultsIn(text.toString()).length > 0,
    ));
