import { encodeUpdate, importManifest, parseManifest, textOf } from "areia/live";
import type { Manifest } from "areia/live";
import * as Y from "yjs";

import { SAMPLE_FILES } from "./sample-content.ts";

/**
 * The sample project both the editor and the worker start from: every
 * live project is provisioned with it, and local `/` fills from it. One
 * module so the two can never disagree about what "the sample" holds.
 */

/** The sample project as path-to-source, `studio.json` included. */
export const sampleFiles = (): Map<string, string> => new Map(Object.entries(SAMPLE_FILES));

/** The sample manifest with `copies` extra artboards, like `?copies=`. */
const sampleManifest = (files: Map<string, string>, copies: number): Manifest => {
  const parsed = parseManifest(String(files.get("studio.json") ?? "{}"));

  const artboards = [...parsed.artboards];

  for (let i = 0; i < copies; i += 1) {
    const source = parsed.artboards[i % parsed.artboards.length];

    if (source) {
      artboards.push({
        ...source,
        id: `${source.id}-copy-${String(i)}`,
        name: `${source.name} (${String(i + 2)})`,
        x: source.x + 13_000 + Math.floor(i / parsed.artboards.length) * 13_000,
      });
    }
  }

  return { ...parsed, artboards };
};

/** Fill a fresh document with the sample: files first, then the canvas. */
export const fillSampleDoc = (doc: Y.Doc, copies: number): void => {
  const files = sampleFiles();
  const manifest = sampleManifest(files, copies);
  files.delete("studio.json");

  doc.transact(() => {
    for (const [path, content] of files) {
      textOf(doc, path).insert(0, content);
    }

    importManifest(doc, manifest);
  });
};

/** The sample as one coded update, for the room to adopt at provision. */
export const buildSampleUpdate = (copies: number): string => {
  const doc = new Y.Doc();
  fillSampleDoc(doc, copies);

  return encodeUpdate(Y.encodeStateAsUpdate(doc));
};
