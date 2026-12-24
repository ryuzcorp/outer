/**
 * The timeline's arithmetic: rows placed on the composition's clock, and
 * where a drag lands.
 */
import { expect, test } from "vite-plus/test";

import {
  animationTarget,
  dragTiming,
  easingCurve,
  readRows,
  stepFrame,
  tickStep,
  timelineEnd,
  trackAt,
  zoomScroll,
} from "../editor/timeline/model.ts";
import type { Row } from "../editor/timeline/model.ts";

const BOARD = `import * as stylex from "@stylexjs/stylex";
import { Clip } from "areia";
import { Card, title } from "../ui.tsx";

const rise = stylex.keyframes({ from: { opacity: 0 }, to: { opacity: 1 } });
const styles = stylex.create({
  line: { animationDelay: "0.5s", animationDuration: "1s", animationName: rise },
  spin: { animationDuration: "2s", animationIterationCount: "infinite", animationName: rise },
  twice: { animationDuration: 300, animationIterationCount: 2, animationName: rise },
  dot: { animationDuration: "1s", animationName: rise },
});

export default function Board() {
  return (
    <div>
      <Clip start={1000} duration={4000}>
        <p {...stylex.attrs(styles.line)}>First line</p>
        <Clip start={200}>
          <b {...stylex.attrs(styles.line)}>Second</b>
          <Card />
        </Clip>
      </Clip>
      <h1 {...stylex.attrs(title)}>Headline</h1>
      <i {...stylex.attrs(styles.spin)} />
      <u {...stylex.attrs(styles.twice)}>Blink</u>
      <s {...stylex.attrs(styles.dot)} style={{ animationDelay: "1s" }}>Dot</s>
    </div>
  );
}
`;

const UI = `import * as stylex from "@stylexjs/stylex";
const fade = stylex.keyframes({ from: { opacity: 0 }, to: { opacity: 1 } });
const styles = stylex.create({
  card: { animationDuration: "1s", animationName: fade },
  title: { animationDelay: "100ms", animationDuration: "1s", animationName: fade },
  unused: { animationDuration: "9s", animationName: fade },
});
export const { title } = styles;
export const Card = () => <div {...stylex.attrs(styles.card)}>A card</div>;
export const Other = () => <div {...stylex.attrs(styles.unused)}>Never shown</div>;
`;

const files = new Map([
  ["motion/board.tsx", BOARD],
  ["ui.tsx", UI],
]);

const { rows } = readRows(files, "motion/board.tsx");

const row = (id: string): Row => {
  const found = rows.find((entry) => entry.id === id);

  if (!found) {
    throw new Error(`no row ${id}`);
  }

  return found;
};

test("clips offset what they hold, through nesting and imported components", () => {
  expect(row("Clip#0")).toMatchObject({ delay: 1000, offset: 0 });
  expect(row("Clip#1")).toMatchObject({ delay: 200, name: "Second", offset: 1000 });
  // The card is written in ui.tsx and placed by where the board uses it.
  expect(row("styles.card")).toMatchObject({ file: "ui.tsx", name: "A card", offset: 1200 });
});

test("a style shared by elements is one bar at its first use", () => {
  const shared = rows.filter((entry) => entry.id === "styles.line");

  expect(shared).toHaveLength(1);
  expect(shared[0]).toMatchObject({ delay: 500, name: "First line", offset: 1000 });
  expect(shared[0]?.elements).toHaveLength(2);
});

test("an exported style is found where it is used; unrendered parts are left out", () => {
  expect(row("styles.title")).toMatchObject({ file: "ui.tsx", name: "Headline", offset: 0 });
  expect(rows.some((entry) => entry.id === "styles.unused")).toBe(false);
});

test("an import that names no file leaves the timeline standing", () => {
  const odd = new Map(files).set("motion/board.tsx", `import X from "./%";\n${BOARD}`);

  expect(readRows(odd, "motion/board.tsx").rows).toHaveLength(rows.length);
});

test("a held track is found by where it is, and not once it was retimed", () => {
  const clip = row("Clip#0");
  const inserted = BOARD.replace("<div>", "<div>\n      <Clip start={5}>new</Clip>");
  const moved = clip.start + inserted.length - BOARD.length;

  // The inserted clip took the id `Clip#0`; the held one is now `Clip#1`.
  expect(trackAt(inserted, moved, clip)).toBe("Clip#1");
  expect(trackAt(inserted.replace("start={1000}", "start={900}"), moved, clip)).toBeNull();
  expect(trackAt(inserted, moved + 1, clip)).toBeNull();
});

test("a timing the element overrides itself is locked", () => {
  expect(row("styles.dot").locked).toBeDefined();
  expect(row("styles.line").locked).toBeUndefined();
});

test("the clock ends with the last thing that ends", () => {
  // The outer clip ends at 5 s; the endless spin does not count.
  expect(timelineEnd(rows)).toBe(5000);
  expect(timelineEnd([row("styles.spin")])).toBe(2000);
  expect(timelineEnd([row("styles.twice")])).toBe(600);
  expect(timelineEnd([])).toBe(0);
});

test("a move snaps either edge to a target, else lands on a frame", () => {
  const line = row("styles.line");
  const snapping = { targets: [3000], threshold: 60 };

  // Starts at 1500, ends at 2500: the end is 40 ms short of the target.
  expect(dragTiming(line, "move", 460, snapping)).toEqual({ delay: 1000 });
  // Nothing near: 1600 rounds to frame 48.
  expect(dragTiming(line, "move", 101, snapping)).toEqual({ delay: 600 });
  expect(dragTiming(line, "move", 101, null)).toEqual({ delay: 601 });
  expect(dragTiming(line, "move", -5000, null)).toEqual({ delay: 0 });
});

test("a resize moves the right edge and keeps at least a frame", () => {
  const line = row("styles.line");

  expect(dragTiming(line, "resize", 470, { targets: [3000], threshold: 60 })).toEqual({
    duration: 1500,
  });
  expect(dragTiming(line, "resize", -5000, null)).toEqual({ duration: 33 });
});

test("presets go to the picked bar, else the canvas selection, else the artboard", () => {
  const read = readRows(files, "motion/board.tsx");
  const [first] = row("styles.line").elements;

  if (!first) {
    throw new Error("the shared style has no element");
  }

  expect(animationTarget(read, row("styles.spin"), null)).toMatchObject({
    removable: true,
    current: { id: "styles.spin" },
  });
  expect(animationTarget(read, undefined, first)).toMatchObject({
    element: first,
    removable: true,
  });
  expect(animationTarget(read, undefined, null)).toMatchObject({
    current: undefined,
    element: read.root,
    removable: false,
  });
});

test("zooming keeps the time under the pointer", () => {
  const scroll = zoomScroll(100, 300, 0.1, 0.25);

  expect((scroll + 100) / 0.25).toBeCloseTo((300 + 100) / 0.1);
});

test("ruler steps are round and far enough apart", () => {
  expect(tickStep(0.1)).toBe(1000);
  expect(tickStep(1)).toBe(100);
});

test("a frame step first lands on the grid", () => {
  expect(stepFrame(50, 1, 1000)).toBeCloseTo(66.67, 1);
  expect(stepFrame(50, -1, 1000)).toBeCloseTo(33.33, 1);
  expect(stepFrame(990, 1, 1000)).toBe(1000);
});

test("only a single Bezier has a curve to draw", () => {
  expect(easingCurve("ease-out")).toEqual([0, 0, 0.58, 1]);
  expect(easingCurve("cubic-bezier(0.3, -0.5, 0.6, 1.5)")).toEqual([0.3, -0.5, 0.6, 1.5]);
  expect(easingCurve("steps(4)")).toBeNull();
  expect(easingCurve("cubic-bezier(0, 0, 1)")).toBeNull();
});
