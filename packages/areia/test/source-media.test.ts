/**
 * Pictures and sounds as elements: inserting an `<img>` or `Audio` for a
 * project file, replacing a picture's file, and the description and sound
 * numbers. Every result still parses and compiles, and locked elements are
 * refused.
 */
import { expect, test } from "vite-plus/test";

import { compileEntries } from "../src/compiler/index.ts";
import { AreiaError } from "../src/runtime/error.ts";
import { faultsIn } from "../src/live/merge.ts";
import { formatMedia } from "../src/live/media.ts";
import type { ProjectFiles } from "../src/project.ts";
import {
  insertMedia,
  mediaKind,
  mediaName,
  mediaSpecifier,
  readAlt,
  readAudioProps,
  replaceMedia,
  writeAlt,
  writeAudioProp,
} from "../src/source/media.ts";
import { readLayers } from "../src/source/structure.ts";
import type { Layer } from "../src/source/structure.ts";
import { expectSound, readSample } from "./source-invariants.ts";

/** The first `tag` anywhere in the tree. */
const find = (layers: readonly Layer[], tag: string): Layer => {
  const queue: Layer[] = layers.flatMap((layer) => [layer, ...layer.children]);

  for (const layer of queue) {
    if (layer.tag === tag) {
      return layer;
    }

    queue.push(...layer.children);
  }

  throw new Error(`no <${tag}> in the source`);
};

const FILE = "pages/pricing.tsx";

const LINE_A = formatMedia({
  hash: "a".repeat(64),
  size: 42,
  type: "image/png",
});

const LINE_B = formatMedia({
  hash: "b".repeat(64),
  size: 43,
  type: "audio/mpeg",
});

const files = (): ProjectFiles =>
  new Map(readSample())
    .set("media/hero-photo.png", LINE_A)
    .set("media/theme-song.mp3", LINE_B)
    .set("media/other.png", formatMedia({ hash: "c".repeat(64), size: 44, type: "image/png" }));

/** The sample file's text. */
const sampleText = (name: string): string => String(files().get(name) ?? "");

const sound = (before: string, after: string): void => {
  expect(faultsIn(after)).toEqual([]);
  expectSound(files(), FILE, before, after);
  expect(() => compileEntries(new Map(files()).set(FILE, after), [FILE])).not.toThrow();
};

/** The offset of the first `text` in `source`. */
const at = (source: string, text: string): number => {
  const index = source.indexOf(text);

  if (index === -1) {
    throw new Error(`no ${text} in the source`);
  }

  return index;
};

test("an image inserts with its import and a fitting style", () => {
  const before = sampleText(FILE);
  const target = find(readLayers(before), "h2").start;
  const edit = insertMedia(before, FILE, "image", "media/hero-photo.png", target, "after");

  sound(before, edit.source);
  expect(edit.source).toContain('import heroPhoto from "../media/hero-photo.png";');
  expect(edit.source).toContain('<img src={heroPhoto} alt=""');
  expect(edit.source).toContain('maxWidth: "100%"');
  expect(edit.source).toContain('height: "auto"');
  expect(edit.source).toContain('display: "block"');
  expect(edit.start).not.toBeNull();
});

test("the file's own import is reused and a taken name stays free", () => {
  const before = sampleText(FILE);

  const withImport = before.replace(
    'import * as stylex from "@stylexjs/stylex";',
    'import * as stylex from "@stylexjs/stylex";\nimport heroPhoto from "../media/other.png";',
  );

  const placed = find(readLayers(withImport), "h2").start;
  const first = insertMedia(withImport, FILE, "image", "media/hero-photo.png", placed, "after");

  // The same file through another name gets a free readable name of its own.
  expect(first.source).toContain('import heroPhoto2 from "../media/hero-photo.png";');
  expect(first.source).toContain("<img src={heroPhoto2}");

  const placedAgain = find(readLayers(first.source), "h2").start;

  const again = insertMedia(
    first.source,
    FILE,
    "image",
    "media/hero-photo.png",
    placedAgain,
    "after",
  );

  expect(again.source).not.toContain("heroPhoto3");
  expect(again.source.match(/<img src=\{heroPhoto2\}/gu)).toHaveLength(2);
  sound(before, again.source);
});

test("a sound inserts as the areia Audio component", () => {
  const before = sampleText(FILE);
  const target = find(readLayers(before), "p").start;
  const edit = insertMedia(before, FILE, "sound", "media/theme-song.mp3", target, "after");

  sound(before, edit.source);
  expect(edit.source).toContain('import themeSong from "../media/theme-song.mp3";');
  expect(edit.source).toContain('import { Audio } from "areia";');
  expect(edit.source).toContain("<Audio src={themeSong} />");
});

test("a locked element refuses the picture", () => {
  const before = [
    'import * as stylex from "@stylexjs/stylex";',
    "",
    "export default function Maybe({ wet }: { wet: boolean }) {",
    "  return <div>{wet ? <p>Rain</p> : null}</div>;",
    "}",
    "",
  ].join("\n");

  const item = at(before, "<p>");
  let message = "";

  try {
    insertMedia(before, FILE, "image", "media/hero-photo.png", item, "after");
  } catch (error) {
    message = error instanceof AreiaError && error.code === "EDIT_LOCKED" ? error.message : "";
  }

  expect(message).toBe("This only shows under a condition, so change it in the code.");
});

test("breaking source refuses to parse", () => {
  expect(() =>
    insertMedia("export default (", FILE, "image", "media/hero-photo.png", 0, "after"),
  ).toThrow();
});

test("replacing points the picture at the new file", () => {
  const before = sampleText(FILE);
  const target = find(readLayers(before), "h2").start;
  const inserted = insertMedia(before, FILE, "image", "media/hero-photo.png", target, "after");
  const start = inserted.start ?? 0;

  const replaced = replaceMedia(inserted.source, FILE, start, "media/theme-song.mp3", {
    tag: "t",
  });

  sound(before, replaced.source);
  expect(replaced.source).toContain('import themeSong_t from "../media/theme-song.mp3";');
  expect(replaced.source).toContain("<img src={themeSong_t}");
  expect(replaced.source).not.toContain("<img src={heroPhoto}");
  // Nothing else reads the old file: its import leaves with it.
  expect(replaced.source).not.toContain("hero-photo");
});

test("replacing keeps the old import while another picture reads it", () => {
  const before = sampleText(FILE);
  const target = find(readLayers(before), "h2").start;
  const first = insertMedia(before, FILE, "image", "media/hero-photo.png", target, "after");
  const middle = first.start ?? 0;

  const second = insertMedia(first.source, FILE, "image", "media/hero-photo.png", middle, "after");

  const start = second.start ?? 0;

  const replaced = replaceMedia(second.source, FILE, start, "media/other.png", {
    tag: "t",
  });

  expect(replaced.source).toContain("<img src={other_t}");
  expect(replaced.source).toContain('import heroPhoto from "../media/hero-photo.png";');
});

test("replacing anything but a picture or a sound is refused", () => {
  const before = sampleText(FILE);
  const target = find(readLayers(before), "h2").start;

  expect(() => replaceMedia(before, FILE, target, "media/hero-photo.png")).toThrow(
    "Select a picture or a sound to replace its file.",
  );
});

test("a renamed Audio import still reads as a sound", () => {
  const before = sampleText(FILE);
  const target = find(readLayers(before), "p").start;

  const edit = insertMedia(before, FILE, "sound", "media/theme-song.mp3", target, "after", {
    tag: "t",
  });

  const renamed = edit.source
    .replace('import { Audio as Audio_t } from "areia";', 'import { Audio as Clip } from "areia";')
    .replaceAll("Audio_t", "Clip");

  const { start } = find(readLayers(renamed), "Clip");

  expect(mediaKind(renamed, start)).toBe("sound");
  expect(mediaSpecifier(renamed, start)).toBe("../media/theme-song.mp3");
  expect(mediaName(renamed, start)).toBe("theme-song.mp3");
  expect(readAudioProps(renamed, start)).toEqual(new Map());

  const replaced = replaceMedia(renamed, FILE, start, "media/hero-photo.png", { tag: "t" });

  expect(replaced.source).toContain('import heroPhoto_t from "../media/hero-photo.png";');
  expect(replaced.source).toContain("<Clip src={heroPhoto_t}");
  expect(replaced.source).not.toContain("theme-song");
  expect(mediaKind(replaced.source, find(readLayers(replaced.source), "Clip").start)).toBe("sound");
});

test("the inspector reads the file name and the description", () => {
  const before = sampleText(FILE);
  const target = find(readLayers(before), "h2").start;
  const edit = insertMedia(before, FILE, "image", "media/hero-photo.png", target, "after");
  const start = edit.start ?? 0;

  expect(mediaSpecifier(edit.source, start)).toBe("../media/hero-photo.png");
  expect(mediaName(edit.source, start)).toBe("hero-photo.png");
  expect(readAlt(edit.source, start)).toBe("");

  const described = writeAlt(edit.source, start, "A boat at dawn");

  expect(readAlt(described.source, start)).toBe("A boat at dawn");
  expect(described.source).toContain('alt={"A boat at dawn"}');
  sound(before, described.source);
});

test("the inspector reads and writes the sound's own numbers", () => {
  const before = sampleText(FILE);
  const target = find(readLayers(before), "p").start;
  const edit = insertMedia(before, FILE, "sound", "media/theme-song.mp3", target, "after");
  const start = edit.start ?? 0;

  expect(mediaName(edit.source, start)).toBe("theme-song.mp3");
  expect(readAudioProps(edit.source, start)).toEqual(new Map());

  const louder = writeAudioProp(edit.source, start, "volume", 0.5);

  expect(readAudioProps(louder.source, start)?.get("volume")).toBe(0.5);
  expect(louder.source).toContain("volume={0.5}");

  const dropped = writeAudioProp(louder.source, start, "volume", null);

  expect(dropped.source).not.toContain("volume=");
  expect(readAudioProps(dropped.source, start)).toEqual(new Map());
  expect(mediaSpecifier(edit.source, target)).toBeNull();
  sound(before, dropped.source);
});
