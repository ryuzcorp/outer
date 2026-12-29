/**
 * The timeline's arithmetic: rows from the source, time on the composition's
 * clock, snapping and dragging. Times are milliseconds.
 */
import { resolveImport } from "areia/project";
import type { ProjectFiles } from "areia/project";
import { displayMediaName, readTimed, readTracks } from "areia/source";
import type { TimedElement, TimedSource, Timing, Track } from "areia/source";

export const FRAME_RATE = 30;

const FRAME_MS = 1000 / FRAME_RATE;

/** One element's place in the project: its file and the offset of its `<`. */
export interface ElementRef {
  readonly file: string;
  readonly start: number;
}

export interface Row {
  /** `file#track`. Clips and sounds count in source order, so it can move. */
  readonly key: string;
  readonly file: string;
  /** The track id `writeTiming` takes. */
  readonly id: string;
  /** Where the track is declared in its file. */
  readonly start: number;
  readonly kind: Track["kind"];
  /** The element's or clip's own words, else its tag. */
  readonly name: string;
  /** What the bar is: the keyframes, "clip" or "sound". */
  readonly detail: string;
  /** Sum of the clips around it, on the composition's clock. */
  readonly offset: number;
  readonly delay: number;
  /** Absent when a clip or sound has no end of its own. */
  readonly duration?: number;
  /** How often an animation runs; infinite is `Infinity`. */
  readonly iterations: number;
  readonly easing?: string;
  readonly locked?: string;
  /** Every element that shows this timing, first one first. */
  readonly elements: readonly ElementRef[];
}

export interface Rows {
  readonly rows: readonly Row[];
  /** What each rendered element is called, by `file:start`. */
  readonly names: ReadonlyMap<string, string>;
  /** The artboard's outermost element. */
  readonly root: ElementRef | null;
}

interface Parsed {
  readonly timed: TimedSource;
  readonly tracks: readonly Track[];
}

/** An element the artboard renders, with where its declaration starts. */
interface Use extends ElementRef {
  readonly element: TimedElement;
  readonly offset: number;
}

const CODE = /\.tsx?$/u;

/** The artboard's file and everything it imports, parsed. */
const parseGraph = (files: ProjectFiles, entry: string): Map<string, Parsed> => {
  const parsed = new Map<string, Parsed>();
  const queue = new Set([entry]);

  // A Set yields entries added while it is iterated, so this walks the graph.
  for (const file of queue) {
    const content = files.get(file);

    if (content === undefined || !CODE.test(file)) {
      continue;
    }

    try {
      const source = String(content);
      const timed = readTimed(source);
      parsed.set(file, { timed, tracks: readTracks(source) });

      for (const { specifier } of timed.imports.values()) {
        const target = resolveImport(files, file, specifier);

        if (target !== null) {
          queue.add(target);
        }
      }
    } catch {
      // A file that does not parse has no rows; the header names the error.
    }
  }

  return parsed;
};

/**
 * Every element the artboard renders: its default export, then each project
 * component found on the way, offset by the clips around where it is used.
 * The first use of a component places it.
 */
const renderedUses = (
  files: ProjectFiles,
  parsed: ReadonlyMap<string, Parsed>,
  entry: string,
): Use[] => {
  const uses: Use[] = [];
  const seen = new Set<string>();
  const main = parsed.get(entry)?.timed.defaultName;

  if (main === null || main === undefined) {
    return uses;
  }

  const queue = [{ base: 0, file: entry, owner: main }];
  seen.add(`${entry}#${main}`);

  for (const { base, file, owner } of queue) {
    const timed = parsed.get(file)?.timed;

    for (const element of timed?.elements ?? []) {
      if (element.owner !== owner) {
        continue;
      }

      const offset = base + element.clipStart;
      uses.push({ element, file, offset, start: element.start });

      if (!/^[A-Z]/u.test(element.tag)) {
        continue;
      }

      const imported = timed?.imports.get(element.tag);
      let target = { file, owner: element.tag };

      if (imported) {
        const path = resolveImport(files, file, imported.specifier);

        if (path === null) {
          continue;
        }

        const name =
          imported.name === "default" ? parsed.get(path)?.timed.defaultName : imported.name;

        target = { file: path, owner: name ?? "default" };
      }

      const key = `${target.file}#${target.owner}`;

      if (!seen.has(key)) {
        seen.add(key);
        queue.push({ base: offset, ...target });
      }
    }
  }

  return uses;
};

/** The style an element's expression names: `[file, id]`. */
const resolveStyle = (
  files: ProjectFiles,
  parsed: ReadonlyMap<string, Parsed>,
  file: string,
  expression: string,
): string => {
  const timed = parsed.get(file)?.timed;
  const [head = "", ...rest] = expression.split(".");
  const imported = timed?.imports.get(head);
  const path = imported ? resolveImport(files, file, imported.specifier) : null;

  if (imported && path !== null) {
    const target = [imported.name, ...rest].join(".");

    return `${path}#${parsed.get(path)?.timed.aliases.get(target) ?? target}`;
  }

  return `${file}#${timed?.aliases.get(expression) ?? expression}`;
};

/** Every element using each style, rendered ones first in render order. */
const styleUses = (
  files: ProjectFiles,
  parsed: ReadonlyMap<string, Parsed>,
  rendered: readonly Use[],
  placed: ReadonlyMap<string, Use>,
): Map<string, Use[]> => {
  const styled = new Map<string, Use[]>();

  const unrendered: Use[] = [...parsed].flatMap(([file, { timed }]) =>
    timed.elements.flatMap((element) =>
      placed.has(`${file}:${element.start}`)
        ? []
        : [{ element, file, offset: element.clipStart, start: element.start }],
    ),
  );

  for (const use of [...rendered, ...unrendered]) {
    for (const expression of use.element.styles) {
      const key = resolveStyle(files, parsed, use.file, expression);
      const list = styled.get(key);

      if (list) {
        list.push(use);
      } else {
        styled.set(key, [use]);
      }
    }
  }

  return styled;
};

/** The clip or sound element a track was read from. */
const timedElement = (
  file: string,
  timed: TimedSource,
  track: Track,
  placed: ReadonlyMap<string, Use>,
): Use[] => {
  const use = placed.get(`${file}:${track.start}`);

  if (use) {
    return [use];
  }

  return timed.elements.flatMap((element) =>
    element.start === track.start
      ? [{ element, file, offset: element.clipStart, start: element.start }]
      : [],
  );
};

/** A style's inline override on the element beats whatever is written here. */
const overridden = (uses: readonly Use[]): boolean =>
  uses.some(({ element }) =>
    element.overrides.some((name) => name === "animationDelay" || name === "animationDuration"),
  );

/** What the row is called: a sound goes by its file, never its import alias. */
const rowName = (
  files: ProjectFiles,
  track: Track,
  uses: readonly Use[],
  words: string,
): string => {
  if (track.kind !== "audio") {
    return words;
  }

  const [first] = uses;
  const code = first === undefined ? undefined : files.get(first.file);
  const text = code === undefined || code instanceof Uint8Array ? null : code;
  const media = first !== undefined && text !== null ? displayMediaName(text, first.start) : null;

  return media ?? track.label;
};

const rowOfTrack = (
  files: ProjectFiles,
  file: string,
  { iterations }: TimedSource,
  track: Track,
  uses: readonly Use[],
): Row => {
  const [first] = uses;
  const animation = track.kind === "animation";
  const words = first?.element.text || first?.element.tag || track.label;
  let detail = track.label;

  if (!animation) {
    detail = track.kind === "clip" ? "clip" : "sound";
  }

  return {
    delay: track.delay,
    detail,
    duration: track.duration,
    easing: track.easing,
    elements: uses.map((use) => ({ file: use.file, start: use.start })),
    file,
    id: track.id,
    iterations: iterations.get(track.id) ?? 1,
    key: `${file}#${track.id}`,
    kind: track.kind,
    locked:
      track.locked ??
      (animation && overridden(uses) ? "the element sets its own timing" : undefined),
    name: rowName(files, track, uses, words),
    offset: first?.offset ?? 0,
    start: track.start,
  };
};

export const readRows = (files: ProjectFiles, entry: string): Rows => {
  const parsed = parseGraph(files, entry);
  const rendered = renderedUses(files, parsed, entry);
  const placed = new Map(rendered.map((use) => [`${use.file}:${use.start}`, use]));
  const styled = styleUses(files, parsed, rendered, placed);
  const rows: Row[] = [];

  for (const [file, { timed, tracks }] of parsed) {
    for (const track of tracks) {
      const uses =
        track.kind === "animation"
          ? (styled.get(`${file}#${track.id}`) ?? [])
          : timedElement(file, timed, track, placed);

      const shown = uses.filter((use) => placed.has(`${use.file}:${use.start}`));

      // An imported file's parts this artboard never renders are not on its
      // clock. A style nothing is seen to use still lists.
      if (file === entry || uses.length === 0 || shown.length > 0) {
        rows.push(rowOfTrack(files, file, timed, track, shown.length > 0 ? shown : uses));
      }
    }
  }

  const [root] = rendered;

  return {
    names: new Map(
      rendered.map(({ element, file }) => {
        const code = files.get(file);
        const text = code === undefined || code instanceof Uint8Array ? null : code;
        const media = text === null ? null : displayMediaName(text, element.start);

        return [`${file}:${element.start}`, media ?? (element.text || element.tag)];
      }),
    ),
    root: root ? { file: root.file, start: root.start } : null,
    rows,
  };
};

/** The row declared at `start` of `file`. */
export const rowAt = (
  rows: readonly Row[],
  file: string | undefined,
  start: number | null | undefined,
): Row | undefined => rows.find((row) => row.file === file && row.start === start);

/**
 * The id of the track declared at `start` if it still reads as `row` did;
 * null once it is gone or someone else retimed it.
 */
export const trackAt = (source: string, start: number, row: Row): string | null => {
  const track = readTracks(source).find((entry) => entry.start === start);

  return track &&
    track.kind === row.kind &&
    track.delay === row.delay &&
    track.duration === row.duration &&
    track.easing === row.easing
    ? track.id
    : null;
};

/** What a preset would animate, and the bar that goes with it. */
export interface Target {
  readonly current: Row | undefined;
  readonly element: ElementRef | null;
  readonly name: string;
  /** It has an animation to remove. */
  readonly removable: boolean;
}

const uses = (row: Row, ref: ElementRef): boolean =>
  row.elements.some((use) => use.file === ref.file && use.start === ref.start);

/**
 * A picked bar speaks for its first element; else the element selected on
 * the canvas; else the whole artboard.
 */
export const animationTarget = (
  { names, root, rows }: Rows,
  chosen: Row | undefined,
  selected: ElementRef | null,
): Target => {
  const onCanvas = selected ? rows.find((row) => uses(row, selected)) : undefined;
  const current = chosen ?? onCanvas;
  const element = chosen?.elements[0] ?? selected ?? root;

  return {
    current,
    element,
    name:
      current?.name ??
      (selected ? (names.get(`${selected.file}:${selected.start}`) ?? "this element") : null) ??
      "the whole artboard",
    removable:
      element !== null && rows.some((row) => row.kind === "animation" && uses(row, element)),
  };
};

export const rowStart = (row: Row): number => row.offset + row.delay;

/** Where one run of the row ends; an open clip or sound has only its start. */
export const cycleEnd = (row: Row): number => rowStart(row) + (row.duration ?? 0);

/** Where the whole row ends; `Infinity` when it repeats for ever. */
export const rowEnd = (row: Row): number =>
  row.kind === "animation" && row.duration !== undefined && row.duration > 0
    ? rowStart(row) + row.duration * row.iterations
    : cycleEnd(row);

/**
 * The end of the last thing that ends. When everything moving repeats for
 * ever, one round of the longest.
 */
export const timelineEnd = (rows: readonly Row[]): number => {
  const ends = rows.flatMap((row) => (Number.isFinite(rowEnd(row)) ? [rowEnd(row)] : []));

  return Math.max(0, ...(ends.length > 0 ? ends : rows.map(cycleEnd)));
};

/** The frame boundary `count` frames away, first snapping to the grid. */
export const stepFrame = (ms: number, count: number, end: number): number => {
  const position = ms / FRAME_MS;

  // The epsilon absorbs float error, so a time on a boundary counts as on it.
  const frame =
    count > 0 ? Math.floor(position + 1e-6) + count : Math.ceil(position - 1e-6) + count;

  return Math.min(Math.max(frame * FRAME_MS, 0), end);
};

/** Narrowest and widest ruler, in pixels per millisecond. */
const MIN_ZOOM = 0.005;
const MAX_ZOOM = 2;

/** Past this many pixels the browser and the ruler's ticks both struggle. */
const MAX_CONTENT = 200_000;

export const clampZoom = (pixelsPerMs: number, span: number): number =>
  Math.min(Math.max(pixelsPerMs, MIN_ZOOM), MAX_ZOOM, MAX_CONTENT / Math.max(span, 1));

/** The scroll that keeps the time under `pointer` still across a zoom. */
export const zoomScroll = (pointer: number, scroll: number, from: number, to: number): number =>
  Math.max(0, ((scroll + pointer) / from) * to - pointer);

/** A ruler step (1, 2 or 5 times a power of ten) at least `minimum` pixels wide. */
export const tickStep = (pixelsPerMs: number, minimum = 56): number => {
  const rough = minimum / pixelsPerMs;
  const power = 10 ** Math.floor(Math.log10(rough));

  return [1, 2, 5].map((factor) => factor * power).find((step) => step >= rough) ?? 10 * power;
};

export interface Layout {
  /** Where the clock ends: a sequence's length, else the last thing's end. */
  readonly end: number;
  /** What the ruler covers when it shows everything. */
  readonly span: number;
  /** Pixels per ms. */
  readonly zoom: number;
  /** Ruler width in pixels. */
  readonly content: number;
  /** The rows as drawn, a drag's timing applied. */
  readonly rows: readonly Row[];
}

export const layoutOf = (args: {
  readonly rows: readonly Row[];
  /** A sequence's length. */
  readonly duration: number | undefined;
  /** Ruler pixels on screen. */
  readonly width: number;
  /** Room kept after the last bar. */
  readonly tail: number;
  /** Null shows everything. */
  readonly zoom: number | null;
  readonly drag: {
    /** Absent once the dragged track is gone. */
    readonly key: string | undefined;
    readonly timing: Timing;
    readonly zoom: number;
  } | null;
}): Layout => {
  const { drag, duration, rows, tail, width } = args;
  const last = timelineEnd(rows);
  const span = Math.max(duration ?? 0, last) || 1000;
  // The scale stays put while a bar is dragged.
  const zoom = drag?.zoom ?? clampZoom(args.zoom ?? Math.max(width - tail, 100) / span, span);

  const shown = drag
    ? rows.map((row) => (row.key === drag.key ? { ...row, ...drag.timing } : row))
    : rows;

  return {
    content: Math.max(width, Math.max(span, ...shown.map(cycleEnd)) * zoom + tail),
    end: duration ?? last,
    rows: shown,
    span,
    zoom,
  };
};

export interface Snapping {
  /** Times worth landing on: other bars, the playhead, the ends. */
  readonly targets: readonly number[];
  /** How near counts, in ms. */
  readonly threshold: number;
}

/** How far to shift so one of `edges` lands on a target; null when none is near. */
export const snapShift = (
  edges: readonly number[],
  { targets, threshold }: Snapping,
): number | null => {
  let best: number | null = null;

  for (const edge of edges) {
    for (const target of targets) {
      const shift = target - edge;

      if (Math.abs(shift) <= threshold && (best === null || Math.abs(shift) < Math.abs(best))) {
        best = shift;
      }
    }
  }

  return best;
};

const toFrame = (ms: number): number => Math.round(ms / FRAME_MS) * FRAME_MS;

/** What other rows, the playhead and the sequence offer to snap to. */
export const snapTargets = (
  rows: readonly Row[],
  dragged: string,
  playhead: number,
  end: number,
): number[] => [
  0,
  playhead,
  end,
  ...rows
    .filter((row) => row.key !== dragged)
    .flatMap((row) =>
      row.duration === undefined ? [rowStart(row)] : [rowStart(row), cycleEnd(row)],
    ),
];

/**
 * The timing a drag of `delta` ms asks for. Moving snaps either edge,
 * resizing the right one; with no target near, the edge lands on a frame.
 * `snapping` null drags freely.
 */
export const dragTiming = (
  row: Row,
  mode: "move" | "resize",
  delta: number,
  snapping: Snapping | null,
  drawnEnd = cycleEnd(row),
): Timing => {
  const start = rowStart(row);

  if (mode === "resize") {
    let end = drawnEnd + delta;

    if (snapping) {
      const shift = snapShift([end], snapping);
      end = shift === null ? toFrame(end) : end + shift;
    }

    return { duration: Math.max(Math.round(FRAME_MS), Math.round(end - start)) };
  }

  let next = start + delta;

  if (snapping) {
    const edges = row.duration === undefined ? [next] : [next, next + row.duration];
    const shift = snapShift(edges, snapping);
    next = shift === null ? toFrame(next) : next + shift;
  }

  // A delay goes no lower than 0, or than the negative one it already has.
  return { delay: Math.max(Math.min(0, row.delay), Math.round(next - row.offset)) };
};

export const formatSeconds = (ms: number): string => `${(ms / 1000).toFixed(2)} s`;

export type Curve = readonly [number, number, number, number];

const NAMED_CURVES = new Map<string, Curve>([
  ["linear", [0, 0, 1, 1]],
  ["ease", [0.25, 0.1, 0.25, 1]],
  ["ease-in", [0.42, 0, 1, 1]],
  ["ease-out", [0, 0, 0.58, 1]],
  ["ease-in-out", [0.42, 0, 0.58, 1]],
]);

const BEZIER = /^cubic-bezier\((?<points>[^)]*)\)$/u;

/** The control points of an easing that is one cubic Bezier; null otherwise. */
export const easingCurve = (easing: string): Curve | null => {
  const named = NAMED_CURVES.get(easing);

  if (named) {
    return named;
  }

  const [x1, y1, x2, y2, ...rest] = (BEZIER.exec(easing)?.groups?.["points"] ?? "")
    .split(",")
    .map((part) => (part.trim() === "" ? Number.NaN : Number(part)));

  return x1 !== undefined &&
    y1 !== undefined &&
    x2 !== undefined &&
    y2 !== undefined &&
    rest.length === 0 &&
    [x1, y1, x2, y2].every(Number.isFinite)
    ? [x1, y1, x2, y2]
    : null;
};
