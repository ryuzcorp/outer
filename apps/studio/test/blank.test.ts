/**
 * The two starting points: blank (one empty page) and the sample (the
 * 30-artboard Northwind site). The blank file holds exactly the source
 * the editor's `+ Artboard` page inserts; the sample keeps its shape.
 */
import { compileEntries } from "areia/compiler";
import { decodeUpdate, parseManifest, readManifest, textOf } from "areia/live";
import { newArtboardSource } from "areia/source";
import { expect, test } from "vite-plus/test";
import * as Y from "yjs";

import {
  BLANK_FILE,
  blankManifest,
  blankSource,
  buildBlankUpdate,
  fillBlankDoc,
} from "../blank.ts";
import { buildSampleUpdate, sampleFiles } from "../sample.ts";

test("blank starts from one empty page at /", () => {
  expect(blankSource()).toBe(newArtboardSource("page", "Page"));
  expect(BLANK_FILE).toBe("pages/page.tsx");
  expect(blankManifest()).toEqual({
    artboards: [
      {
        file: "pages/page.tsx",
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

  const doc = new Y.Doc();
  fillBlankDoc(doc);

  expect(readManifest(doc)).toEqual(blankManifest());
  expect(textOf(doc, "pages/page.tsx").toString()).toBe(blankSource());
});

test("blank compiles like the editor pages it shares its source with", () => {
  expect(() => compileEntries(new Map([[BLANK_FILE, blankSource()]]), [BLANK_FILE])).not.toThrow();
});

test("blank and sample provision as one coded update each", () => {
  const blank = new Y.Doc();
  Y.applyUpdate(blank, decodeUpdate(buildBlankUpdate()));

  expect(readManifest(blank)).toEqual(blankManifest());

  const sample = new Y.Doc();
  Y.applyUpdate(sample, decodeUpdate(buildSampleUpdate(0)));

  const manifest = readManifest(sample);

  expect(manifest.artboards).toHaveLength(30);
  expect(manifest).toEqual(parseManifest(String(sampleFiles().get("studio.json"))));
});
