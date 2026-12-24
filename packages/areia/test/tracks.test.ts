import { readFileSync } from "node:fs";
import path from "node:path";

import { expect, test } from "vite-plus/test";

import { AreiaError } from "../src/runtime/error.ts";
import { readTimed } from "../src/source/timed.ts";
import { readTracks, writeTiming } from "../src/source/tracks.ts";

const fixture = `import * as stylex from "@stylexjs/stylex";
import { create as sx } from "@stylexjs/stylex";

const rise = stylex.keyframes({
  from: { opacity: 0 },
  to: { opacity: 1 },
});

export const styles = stylex.create({
  first: {
    animationDelay: "200ms",
    animationDuration: "0.5s",
    animationName: rise,
    animationTimingFunction: "cubic-bezier(0.22, 1, 0.36, 1)",
  },
  second: {
    animationDuration: 700,
    animationName: rise,
  },
});

const other = sx({
  third: {
    animationDelay: -100,
    animationDuration: \`600ms\`,
    animationName: rise,
    animationTimingFunction: 'ease-in-out',
  },
});
`;

const trackOrThrow = (id: string) => {
  const track = readTracks(fixture).find((entry) => entry.id === id);

  if (track === undefined) {
    throw new Error(`missing track ${id}`);
  }

  return track;
};

test("reads ids, kinds, labels and values in source order", () => {
  const tracks = readTracks(fixture);
  expect(tracks.map((track) => track.id)).toEqual(["styles.first", "styles.second", "other.third"]);
  expect(trackOrThrow("styles.first")).toEqual({
    delay: 200,
    duration: 500,
    easing: "cubic-bezier(0.22, 1, 0.36, 1)",
    id: "styles.first",
    kind: "animation",
    label: "rise",
    start: fixture.indexOf("first:"),
  });
});

test("track starts point at the namespace key", () => {
  expect(trackOrThrow("styles.second").start).toBe(fixture.indexOf("second:"));
  expect(trackOrThrow("other.third").start).toBe(fixture.indexOf("third:"));
});

test("omitted timing falls back to delay 0, duration 0 and ease", () => {
  expect(trackOrThrow("styles.second")).toEqual({
    delay: 0,
    duration: 700,
    easing: "ease",
    id: "styles.second",
    kind: "animation",
    label: "rise",
    start: fixture.indexOf("second:"),
  });
});

test("reads bare numbers as ms, negatives and templates", () => {
  expect(trackOrThrow("other.third")).toEqual({
    delay: -100,
    duration: 600,
    easing: "ease-in-out",
    id: "other.third",
    kind: "animation",
    label: "rise",
    start: fixture.indexOf("third:"),
  });
});

test("renamed namespace import resolves", () => {
  const source = `import * as sx from "@stylexjs/stylex";
const styles = sx.create({ box: { animationDelay: "10ms", animationName: rise } });
`;

  expect(readTracks(source)).toEqual([
    {
      delay: 10,
      duration: 0,
      easing: "ease",
      id: "styles.box",
      kind: "animation",
      label: "rise",
      start: source.indexOf("box:"),
    },
  ]);
});

test("plain named create import resolves", () => {
  const source = `import { create } from "@stylexjs/stylex";
const styles = create({ box: { animationDelay: "10ms", animationName: rise } });
`;

  expect(readTracks(source).map((track) => track.id)).toEqual(["styles.box"]);
});

test("other modules named create are ignored", () => {
  const source = `import { create } from "zustand";
const styles = create({ box: { animationDelay: "10ms", animationName: rise } });
`;

  expect(readTracks(source)).toEqual([]);
});

test("writes only the delay literal, preserving quotes and siblings", () => {
  const out = writeTiming(fixture, "styles.first", { delay: 900 });
  expect(out).toContain('animationDelay: "900ms"');
  expect(out).toContain('animationDuration: "0.5s"');
  expect(out).toContain('animationTimingFunction: "cubic-bezier(0.22, 1, 0.36, 1)"');
  expect(out.replace('"900ms"', '"200ms"')).toBe(fixture);
});

test("converts ms into the seconds unit already used", () => {
  const out = writeTiming(fixture, "styles.first", { duration: 900 });
  expect(out).toContain('animationDuration: "0.9s"');
  expect(out.replace('"0.9s"', '"0.5s"')).toBe(fixture);
});

test("preserves single quotes and backticks", () => {
  const out = writeTiming(fixture, "other.third", {
    duration: 900,
    easing: "ease",
  });

  expect(out).toContain("animationDuration: `900ms`");
  expect(out).toContain("animationTimingFunction: 'ease'");
});

test("writes bare numbers without adding a unit", () => {
  const out = writeTiming(fixture, "styles.second", { duration: 900 });
  expect(out).toContain("animationDuration: 900,");
  expect(out.replace("animationDuration: 900,", "animationDuration: 700,")).toBe(fixture);
});

test("negative delay replaces the whole unary literal", () => {
  const out = writeTiming(fixture, "other.third", { delay: -250 });
  expect(out).toContain("animationDelay: -250,");
});

test("equal values return the identical source", () => {
  expect(writeTiming(fixture, "styles.first", { delay: 200 })).toBe(fixture);
  expect(writeTiming(fixture, "styles.first", { duration: 500 })).toBe(fixture);
  expect(writeTiming(fixture, "styles.first", {})).toBe(fixture);
});

test("missing delay is inserted after animationName with matching indent", () => {
  const source = `import * as stylex from "@stylexjs/stylex";
const styles = stylex.create({
  box: {
    animationDuration: "700ms",
    animationName: rise,
  },
});
`;

  const out = writeTiming(source, "styles.box", { delay: 200 });
  expect(out).toBe(`import * as stylex from "@stylexjs/stylex";
const styles = stylex.create({
  box: {
    animationDuration: "700ms",
    animationName: rise,
    animationDelay: "200ms",
  },
});
`);
});

test("insertion matches CRLF line endings", () => {
  const source =
    'import * as stylex from "@stylexjs/stylex";\r\n' +
    "const styles = stylex.create({\r\n" +
    "  box: {\r\n" +
    "    animationName: rise,\r\n" +
    "  },\r\n" +
    "});\r\n";

  const out = writeTiming(source, "styles.box", { delay: 200 });
  expect(out).toContain('animationName: rise,\r\n    animationDelay: "200ms"');
  expect(out.replaceAll("\r\n", "")).not.toContain("\n");
});

test("edits land correctly after emoji and multibyte text", () => {
  const source = `import * as stylex from "@stylexjs/stylex";
// 🎬 launch 🚀 café
const styles = stylex.create({
  box: {
    animationDelay: "200ms",
    animationName: rise,
  },
});
`;

  const out = writeTiming(source, "styles.box", { delay: 900 });
  expect(out).toContain("// 🎬 launch 🚀 café");
  expect(out).toContain('animationDelay: "900ms"');
  expect(out.replace('"900ms"', '"200ms"')).toBe(source);
});

const lockedSource = (value: string) => `import * as stylex from "@stylexjs/stylex";
const styles = stylex.create({
  box: {
    animationDelay: ${value},
    animationName: rise,
  },
});
`;

test("identifier timing is locked", () => {
  const source = lockedSource("DELAY");
  const [track] = readTracks(source);
  expect(track?.locked).toEqual(expect.any(String));
  expect(() => writeTiming(source, "styles.box", { delay: 1 })).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
});

test("conditional timing is locked", () => {
  const source = lockedSource('{ default: "200ms", ":hover": "400ms" }');
  expect(readTracks(source)[0]?.locked).toEqual(expect.any(String));
  expect(() => writeTiming(source, "styles.box", { delay: 1 })).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
});

test("template with expressions is locked", () => {
  const source = lockedSource(`\`\${ms}ms\``);
  expect(readTracks(source)[0]?.locked).toEqual(expect.any(String));
  expect(() => writeTiming(source, "styles.box", { delay: 1 })).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
});

test("comma-separated string timing is locked", () => {
  const source = lockedSource('"100ms, 200ms"');
  expect(readTracks(source)[0]?.locked).toEqual(expect.any(String));
  expect(() => writeTiming(source, "styles.box", { delay: 1 })).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
});

test("array timing is locked", () => {
  const source = lockedSource('["100ms", "200ms"]');
  expect(readTracks(source)[0]?.locked).toEqual(expect.any(String));
  expect(() => writeTiming(source, "styles.box", { delay: 1 })).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
});

test("array animationName is locked", () => {
  const source = `import * as stylex from "@stylexjs/stylex";
const styles = stylex.create({
  box: {
    animationDelay: "200ms",
    animationName: [rise, fall],
  },
});
`;

  expect(readTracks(source)[0]?.locked).toEqual(expect.any(String));
  expect(() => writeTiming(source, "styles.box", { delay: 1 })).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
});

test("function namespace is locked", () => {
  const source = `import * as stylex from "@stylexjs/stylex";
const styles = stylex.create({
  box: (active: boolean) => ({ animationName: rise }),
});
`;

  const [track] = readTracks(source);
  expect(track?.id).toBe("styles.box");
  expect(track?.locked).toEqual(expect.any(String));
  expect(() => writeTiming(source, "styles.box", { delay: 1 })).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
});

test("function namespace without animationName is not a track", () => {
  const source = `import * as stylex from "@stylexjs/stylex";
const styles = stylex.create({
  fade: (active: boolean) => ({ opacity: active ? 1 : 0 }),
});
`;

  expect(readTracks(source)).toEqual([]);
  expect(() => writeTiming(source, "styles.fade", { delay: 1 })).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
});

test("spread namespace is locked", () => {
  const source = `import * as stylex from "@stylexjs/stylex";
const styles = stylex.create({
  box: {
    ...base,
    animationDelay: "200ms",
    animationName: rise,
  },
});
`;

  expect(readTracks(source)[0]?.locked).toEqual(expect.any(String));
  expect(() => writeTiming(source, "styles.box", { delay: 1 })).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
});

test("as-const timing is locked", () => {
  const source = lockedSource('"200ms" as const');
  expect(readTracks(source)[0]?.locked).toEqual(expect.any(String));
  expect(() => writeTiming(source, "styles.box", { delay: 1 })).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
});

test("unknown track throws EDIT_LOCKED without writing", () => {
  let error: unknown;

  try {
    writeTiming(fixture, "styles.missing", { delay: 1 });
  } catch (error_) {
    error = error_;
  }

  expect(error).toBeInstanceOf(AreiaError);

  if (error instanceof AreiaError) {
    expect(error.code).toBe("EDIT_LOCKED");
  }
});

test("locked write throws EDIT_LOCKED", () => {
  const source = lockedSource("DELAY");
  expect(() => writeTiming(source, "styles.box", { delay: 1 })).toThrow(AreiaError);

  try {
    writeTiming(source, "styles.box", { delay: 1 });
    expect.unreachable();
  } catch (error) {
    expect(error).toBeInstanceOf(AreiaError);

    if (error instanceof AreiaError) {
      expect(error.code).toBe("EDIT_LOCKED");
    }
  }
});

test("rejects non-finite delay and negative duration", () => {
  expect(() => writeTiming(fixture, "styles.first", { delay: Number.NaN })).toThrow(AreiaError);
  expect(() => writeTiming(fixture, "styles.first", { delay: Number.POSITIVE_INFINITY })).toThrow(
    AreiaError,
  );
  expect(() => writeTiming(fixture, "styles.first", { duration: -1 })).toThrow(AreiaError);
});

test("rejects easing that could break out of the string literal", () => {
  for (const easing of [
    'ease"); color: red; ("',
    "ease'",
    "ease\\",
    "ease; color: red",
    "linear()",
    "bounce",
  ]) {
    expect(() => writeTiming(fixture, "styles.first", { easing })).toThrow(AreiaError);
  }
});

test("accepts easing keywords and timing functions", () => {
  for (const easing of [
    "ease",
    "ease-in-out",
    "step-start",
    "cubic-bezier(0.22, 1, 0.36, 1)",
    "cubic-bezier(0.22, 1)",
    "steps(1)",
    "steps(2, jump-start)",
    "linear(0, 0.5 50%, 1)",
  ]) {
    const out = writeTiming(fixture, "styles.first", { easing });
    expect(out).toContain(`animationTimingFunction: "${easing}"`);
  }
});

test("editing styles.headline in hero.tsx changes exactly one literal", () => {
  const heroPath = path.join(import.meta.dirname, "../examples/launch/hero.tsx");

  const source = readFileSync(heroPath, "utf-8");
  expect(source).toContain('animationDelay: "200ms"');
  const out = writeTiming(source, "styles.headline", { delay: 999 });
  expect(out).toContain('animationDelay: "999ms"');
  expect(out.replace('"999ms"', '"200ms"')).toBe(source);
});

test("hero tracks match the composition", () => {
  const heroPath = path.join(import.meta.dirname, "../examples/launch/hero.tsx");

  const source = readFileSync(heroPath, "utf-8");
  const tracks = readTracks(source);
  expect(tracks.map((track) => track.id)).toEqual([
    "styles.cta",
    "styles.headline",
    "styles.island",
    "styles.subline",
    "styles.tide",
  ]);
  expect(tracks.every((track) => track.locked === undefined)).toBe(true);
  expect(tracks.find((track) => track.id === "styles.headline")).toEqual({
    delay: 200,
    duration: 700,
    easing: "cubic-bezier(0.22, 1, 0.36, 1)",
    id: "styles.headline",
    kind: "animation",
    label: "rise",
    start: source.indexOf("headline:"),
  });
  expect(tracks.find((track) => track.id === "styles.island")?.delay).toBe(0);
});

test("a quoted property name is edited in place, not inserted twice", () => {
  const source = lockedSource('"200ms"').replace("animationDelay", '"animationDelay"');

  expect(writeTiming(source, "styles.box", { delay: 350 })).toBe(
    source.replace('"200ms"', '"350ms"'),
  );
});

const clipSource = `import { Audio, Clip as Cut } from "areia";
import * as stylex from "@stylexjs/stylex";

const rise = stylex.keyframes({
  from: { opacity: 0 },
  to: { opacity: 1 },
});

const styles = stylex.create({
  box: {
    animationDelay: "200ms",
    animationName: rise,
  },
});

export const Show = () => (
  <>
    <Cut start={1200} duration={500}>
      <h1>Hi</h1>
    </Cut>
    <Audio src="./tune.mp3" start={2400} />
  </>
);
`;

test("reads clips and audio imported from areia", () => {
  const tracks = readTracks(clipSource);

  expect(tracks.map((track) => track.id)).toEqual(["styles.box", "Clip#0", "Audio#0"]);
  expect(tracks[1]).toEqual({
    delay: 1200,
    duration: 500,
    id: "Clip#0",
    kind: "clip",
    label: "h1",
    start: clipSource.indexOf("<Cut"),
  });
  expect(tracks[2]).toEqual({
    delay: 2400,
    id: "Audio#0",
    kind: "audio",
    label: "./tune.mp3",
    start: clipSource.indexOf("<Audio"),
  });
});

test("counts clips and audio per kind in source order", () => {
  const source = `import { Audio, Clip } from "areia";
export const Show = () => (
  <>
    <Clip start={100}><b /></Clip>
    <Audio src={track} start={200} />
    <Clip start={300}><i /></Clip>
  </>
);
`;

  expect(readTracks(source).map((track) => track.id)).toEqual(["Clip#0", "Audio#0", "Clip#1"]);
  expect(readTracks(source).map((track) => track.label)).toEqual(["b", "track", "i"]);
});

test("sorts animation and clip tracks by file offset", () => {
  const source = `import { Clip } from "areia";
import * as stylex from "@stylexjs/stylex";

export const Show = () => (
  <Clip start={100}><b /></Clip>
);

const styles = stylex.create({
  box: {
    animationDelay: "200ms",
    animationName: rise,
  },
});
`;

  expect(readTracks(source).map((track) => track.id)).toEqual(["Clip#0", "styles.box"]);
});

test("a clip without duration omits it, without children takes its id", () => {
  const source = `import { Clip } from "areia";
export const Show = () => <Clip start={100} />;
`;

  expect(readTracks(source)).toEqual([
    {
      delay: 100,
      id: "Clip#0",
      kind: "clip",
      label: "Clip#0",
      start: source.indexOf("<Clip"),
    },
  ]);
});

test("clips from other modules, lowercase and member tags are ignored", () => {
  const source = `import { Clip } from "./clip.tsx";
import { Audio } from "areia";
export const Show = () => (
  <>
    <Clip start={100}><b /></Clip>
    <clip start={200}><b /></clip>
    <Audio src="./a.mp3" start={300} />
  </>
);
`;

  expect(readTracks(source).map((track) => track.id)).toEqual(["Audio#0"]);
});

test("edits a clip start in place", () => {
  const out = writeTiming(clipSource, "Clip#0", { delay: 900 });
  expect(out).toContain("<Cut start={900} duration={500}>");
  expect(out.replace("start={900}", "start={1200}")).toBe(clipSource);
});

test("inserts a missing clip duration before the closing bracket", () => {
  const source = `import { Clip } from "areia";
export const Show = () => (
  <Clip start={100}>
    <b />
  </Clip>
);
`;

  const out = writeTiming(source, "Clip#0", { duration: 700 });
  expect(out).toContain("<Clip start={100} duration={700}>");
  expect(out.replace(" duration={700}", "")).toBe(source);
});

test("inserts a missing clip start and duration together", () => {
  const source = `import { Clip } from "areia";
export const Show = () => (
  <Clip>
    <b />
  </Clip>
);
`;

  const out = writeTiming(source, "Clip#0", { delay: 200, duration: 700 });
  expect(out).toContain("<Clip start={200} duration={700}>");
});

test("a clip with a variable start is locked", () => {
  const source = `import { Clip } from "areia";
export const Show = () => <Clip start={ms} duration={500}><b /></Clip>;
`;

  const [track] = readTracks(source);
  expect(track?.locked).toEqual(expect.any(String));
  expect(() => writeTiming(source, "Clip#0", { delay: 1 })).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
});

test("a clip that spreads props is locked", () => {
  const source = `import { Clip } from "areia";
export const Show = (props: unknown) => <Clip {...props} start={100}><b /></Clip>;
`;

  expect(readTracks(source)[0]?.locked).toEqual(expect.any(String));
  expect(() => writeTiming(source, "Clip#0", { delay: 1 })).toThrow(
    expect.objectContaining({ code: "EDIT_LOCKED" }),
  );
});

test("easing on a clip throws VALUE_INVALID", () => {
  let error: unknown;

  try {
    writeTiming(clipSource, "Clip#0", { easing: "ease" });
  } catch (error_) {
    error = error_;
  }

  expect(error).toBeInstanceOf(AreiaError);

  if (error instanceof AreiaError) {
    expect(error.code).toBe("VALUE_INVALID");
  }
});

test("a syntax error throws COMPILE_FAILED as line:col without a frame", () => {
  let error: unknown;

  try {
    readTracks("const a = 1;\nconst = ;");
  } catch (error_) {
    error = error_;
  }

  expect(error).toBeInstanceOf(AreiaError);

  if (error instanceof AreiaError) {
    expect(error.code).toBe("COMPILE_FAILED");
    expect(error.message).toMatch(/^\d+:\d+ /u);
    expect(error.message).not.toContain("\n");
  }
});

test("readTimed decodes JSX entities and string expressions in own text", () => {
  const source = `export default () => (
  <div>
    <h1>&#60;b&#62; &amp; &#123;x&#125;</h1>
    <p>{"one\\ntwo"}</p>
  </div>
);
`;

  const timed = readTimed(source);
  const heading = timed.elements.find((element) => element.tag === "h1");
  const paragraph = timed.elements.find((element) => element.tag === "p");

  expect(heading?.text).toBe("<b> & {x}");
  expect(paragraph?.text).toBe("one two");
});
