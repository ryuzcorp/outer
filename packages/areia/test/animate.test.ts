import { expect, test } from "vite-plus/test";

import { compileEntries } from "../src/compiler/index.ts";
import { newArtboardSource } from "../src/source/artboard.ts";
import { readElements } from "../src/source/elements.ts";
import { readLayers } from "../src/source/structure.ts";
import { animate } from "../src/source/styling.ts";
import type { AnimationPreset } from "../src/source/styling.ts";
import { readTracks, writeTiming } from "../src/source/tracks.ts";
import { expectSound, readSample } from "./source-invariants.ts";

const sample = readSample();

const PRESETS: readonly AnimationPreset[] = ["fade", "pulse", "rise", "slide", "spin", "zoom"];

const at = (source: string, text: string): number => {
  const index = source.indexOf(text);

  if (index === -1) {
    throw new Error(`no ${text} in the source`);
  }

  return index;
};

test("every preset writes an animation the timeline can edit", () => {
  const source = newArtboardSource("page", "Hello");
  const heading = at(source, "<h1");

  for (const preset of PRESETS) {
    const edit = animate(source, heading, preset);
    const [track, ...others] = readTracks(edit.source);

    expect(others).toEqual([]);
    expect(track).toMatchObject({ delay: 0, kind: "animation", locked: undefined });

    const timed = writeTiming(edit.source, track?.id ?? "", { delay: 500, duration: 900 });

    expect(readTracks(timed)[0]).toMatchObject({ delay: 500, duration: 900 });
    expectSound(sample, "new.tsx", source, timed);
  }
});

test("changing and removing an animation leaves no unused keyframes", () => {
  const source = newArtboardSource("page", "Hello");
  const faded = animate(source, at(source, "<h1"), "fade");
  const spun = animate(faded.source, faded.start ?? -1, "spin");

  expect(spun.source).not.toContain("fadeIn");
  expect(spun.source).toContain('animationIterationCount: "infinite"');

  const stopped = animate(spun.source, spun.start ?? -1, null);

  expect(stopped.source).toBe(source);
  expect(stopped.start).toBe(at(source, "<h1"));
});

test("an animation shared with another element stays on that element", () => {
  const source = `import * as stylex from "@stylexjs/stylex";

const rise = stylex.keyframes({
  from: { opacity: 0 },
});

const styles = stylex.create({
  line: { animationName: rise, color: "red" },
});

export default () => (
  <div>
    <p {...stylex.attrs(styles.line)}>a</p>
    <p {...stylex.attrs(styles.line)}>b</p>
  </div>
);
`;

  const edit = animate(source, at(source, "<p "), null);

  expect(edit.source).toContain('line2: { color: "red" },');
  expect(edit.source).toContain('line: { animationName: rise, color: "red" },');
  expect(edit.source).toContain("<p {...stylex.attrs(styles.line2)}>a</p>");
  expectSound(sample, "new.tsx", source, edit.source);
});

test("the same preset twice shares one keyframes", () => {
  const source = newArtboardSource("image", "Sale");
  const once = animate(source, at(source, "<h1"), "rise");
  const twice = animate(once.source, at(once.source, "<div"), "rise");

  expect(twice.source.match(/stylex\.keyframes/gu)).toHaveLength(1);
  expectSound(sample, "new.tsx", source, twice.source);
});

test("new artboards compile, show their name and hold odd names as text", () => {
  for (const kind of ["image", "page", "video"] as const) {
    const source = newArtboardSource(kind, "  2 <b>{x}</b>  ");

    expect(() => compileEntries(new Map([["a.tsx", source]]), ["a.tsx"])).not.toThrow();
    expect(readLayers(source)).toHaveLength(1);
    expect(readElements(source).map((element) => element.tag)).toEqual(["div", "h1"]);
    expect(source).toContain("2 &#60;b&#62;&#123;x&#125;&#60;/b&#62;</h1>");
    expect(source).toContain("export default function Artboard2BXB()");
  }

  expect(readTracks(newArtboardSource("video", "")).map((track) => track.kind)).toEqual([
    "animation",
    "clip",
  ]);
});
