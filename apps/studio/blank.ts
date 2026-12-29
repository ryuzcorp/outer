import { encodeUpdate, importManifest, textOf } from "areia/live";
import type { Manifest } from "areia/live";
// The whole `areia/source` index pulls browser-only parsers into the
// worker; this module is dependency-free, so the seed imports it alone.
import { newArtboardSource } from "areia/source/artboard";
import * as Y from "yjs";

/**
 * The blank project every new project starts from: one empty page
 * artboard named "Page" at `/`, 1440 x 1024. Its file holds exactly the
 * source the editor's `+ Artboard` page inserts (`newArtboardSource`),
 * shared — never copied — so the two can never disagree. Only the
 * address differs: fresh editor pages take `/<slug>`, while the first
 * page owns `/` so the project publishes as it is.
 */

/** Where the blank page's component lives. */
export const BLANK_FILE = "pages/page.tsx";

/** The blank page's source, shared with the editor's `+ Artboard` page. */
export const blankSource = (): string => newArtboardSource("page", "Page");

/** The blank project as a manifest: the one page at `/`. */
export const blankManifest = (): Manifest => ({
  artboards: [
    {
      file: BLANK_FILE,
      height: 1024,
      id: "page",
      name: "Page",
      path: "/",
      width: 1440,
      x: 0,
      y: 0,
    },
  ],
  connections: [],
});

/** Fill a fresh document with the blank project: the file, then the canvas. */
export const fillBlankDoc = (doc: Y.Doc): void => {
  doc.transact(() => {
    textOf(doc, BLANK_FILE).insert(0, blankSource());
    importManifest(doc, blankManifest());
  });
};

/** The blank project as one coded update, for the room to adopt at provision. */
export const buildBlankUpdate = (): string => {
  const doc = new Y.Doc();
  fillBlankDoc(doc);

  return encodeUpdate(Y.encodeStateAsUpdate(doc));
};
