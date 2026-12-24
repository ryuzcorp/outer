/**
 * One rule for two writers at once: an update whose author had not seen
 * everything in the files it touches is left out whole when it removes or
 * writes into something already removed, or when it would leave a sound file
 * unsound. Otherwise Yjs merges it as it stands.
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

/** Null when the author had seen all there is. */
export const beforeUpdate = (
  doc: Y.Doc,
  update: Uint8Array,
  { restores, since }: Authorship,
): Before | null => {
  const state = Y.decodeStateVector(Y.encodeStateVector(doc));
  const { ds, structs } = Y.decodeUpdate(update);

  // Text goes in front of the next character its author sees, so in front of
  // a removed one means they missed the removal. An undo puts text back there.
  const overlaps =
    deletesGone(doc, ds) ||
    (!restores &&
      structs.some(
        (struct) =>
          struct instanceof Y.Item &&
          struct.rightOrigin !== null &&
          isGone(structAt(doc, struct.rightOrigin)),
      ));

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
