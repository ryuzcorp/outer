/**
 * The timeline under the canvas, for the selected artboard: one bar per
 * animation, clip and sound on a ruler in seconds. Bars drag and resize,
 * the playhead scrubs and plays, and every change is one edit of the source.
 */
import * as stylex from "@stylexjs/stylex";
import type { ProjectFiles } from "areia/project";
import { animate, mediaKind, writeTiming } from "areia/source";
import type { AnimationPreset, Timing } from "areia/source";
import type { Artboard } from "areia/stage";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { atom, untrack, watch } from "ilha";

import type { SelectedElement } from "../selection.ts";
import { Presets, RowFields } from "./fields.tsx";
import { followBar, followPointer } from "./gestures.ts";
import type { Finish } from "./gestures.ts";
import { Lanes, NAMES, paintPlayhead, TAIL, timeAt, wheelRuler } from "./lanes.tsx";
import type { Surface } from "./lanes.tsx";
import {
  animationTarget,
  cycleEnd,
  layoutOf,
  readRows,
  rowAt,
  rowStart,
  snapTargets,
  stepFrame,
  trackAt,
} from "./model.ts";
import type { ElementRef, Row, Rows, Target } from "./model.ts";
import type { Playback } from "./playback.ts";
import { readPrefs, savePrefs } from "./prefs.ts";
import type { Prefs } from "./prefs.ts";
import { Length, Status, Toolbar } from "./toolbar.tsx";

const MIN_HEIGHT = 140;
const CHANGED = "This bar changed while you were editing it. Try again.";

/** The selected bar's numbers, and the animation presets for what can move. */
const Side = ({
  current,
  onHoldRow,
  onPick,
  onTiming,
  sound,
  target,
}: {
  readonly current: Row | undefined;
  readonly onHoldRow: (row: Row) => void;
  readonly onPick: (preset: AnimationPreset | null) => void;
  readonly onTiming: (row: Row, timing: Timing) => boolean;
  readonly sound: boolean;
  readonly target: Target;
}) => (
  <div {...stylex.attrs(styles.side)}>
    {current ? (
      <RowFields
        onOpen={() => onHoldRow(current)}
        onTiming={(timing) => onTiming(current, timing)}
        row={current}
      />
    ) : null}
    {!sound && target.element ? (
      <Presets name={target.name} onPick={onPick} removable={target.removable} />
    ) : null}
  </div>
);

/** Whether the timeline's target reads a sound, which has no animation presets. */
const targetIsSound = (files: ProjectFiles, element: ElementRef | null): boolean => {
  if (element === null) {
    return false;
  }

  const code = files.get(element.file);

  return (
    code !== undefined &&
    !(code instanceof Uint8Array) &&
    mediaKind(code, element.start) === "sound"
  );
};

/** One change of one file's source. */
export interface SourceChange {
  readonly file: string;
  readonly write: (source: string) => string;
}

export interface TimelineProps {
  readonly artboard: Artboard;
  /** What the canvas shows. */
  readonly files: ProjectFiles;
  readonly element: SelectedElement | null;
  readonly playback: Playback;
  /** Follow one character of a file through every edit; null once it is gone. */
  readonly onHold: (file: string, start: number) => () => number | null;
  /** Apply to the current source as one undo step; a sentence when it cannot. */
  readonly onWrite: (change: SourceChange) => string | null;
  /** Show the canvas with a change applied; null goes back to the document. */
  readonly onPreview: (change: SourceChange | null) => void;
  /** A sequence's length in ms. */
  readonly onDuration: (ms: number) => void;
  /** Short per-tab tag in live projects so generated names never collide. */
  readonly tag?: string;
}

const maxHeight = (): number => Math.max(MIN_HEIGHT, Math.round(window.innerHeight * 0.6));

/** Between the side panels of a smaller screen, the fields go under the lanes. */
const NARROW = "@media (max-width: 1100px)";

const styles = stylex.create({
  body: {
    display: "flex",
    flexDirection: { default: "row", [NARROW]: "column" },
    flexGrow: 1,
    minHeight: 0,
  },
  empty: {
    alignItems: "center",
    color: colors.mutedForeground,
    display: "flex",
    flexWrap: "wrap",
    gap: 8,
    paddingBlock: 6,
    paddingInline: 12,
  },
  resize: {
    backgroundColor: {
      ":focus-visible": colors.ring,
      ":hover": colors.border,
      default: "transparent",
    },
    cursor: "ns-resize",
    height: 5,
    left: 0,
    outlineStyle: "none",
    position: "absolute",
    right: 0,
    top: -3,
    touchAction: "none",
    zIndex: 4,
  },
  root: {
    backgroundColor: colors.card,
    borderTopColor: colors.border,
    borderTopStyle: "solid",
    borderTopWidth: 1,
    display: "flex",
    flexDirection: "column",
    flexShrink: 0,
    fontSize: 13,
    minWidth: 0,
    outlineStyle: "none",
    position: "relative",
  },
  // The fields and the presets sit side by side while there is room.
  side: {
    alignContent: "flex-start",
    borderColor: colors.border,
    borderLeftStyle: { default: "solid", [NARROW]: "none" },
    borderTopStyle: { default: "none", [NARROW]: "solid" },
    borderWidth: 1,
    boxSizing: "border-box",
    display: "flex",
    flexShrink: 0,
    flexWrap: "wrap",
    gap: 12,
    maxHeight: { default: "none", [NARROW]: "50%" },
    minWidth: { default: 240, [NARROW]: 0 },
    overflowY: "auto",
    padding: 10,
    width: { default: "min(44%, 460px)", [NARROW]: "auto" },
  },
});

const animateButton = button({ size: "sm", variant: "outline" });

/** A place in a file, held through everyone's edits. */
interface Place {
  readonly file: string;
  readonly at: () => number | null;
}

/** A bar as it read when it was taken hold of. */
interface Held {
  readonly row: Row;
  readonly at: () => number | null;
}

interface Drag extends Place {
  readonly timing: Timing;
  /** The ruler's scale stays put under the pointer. */
  readonly zoom: number;
}

/** Everything handlers need that must not repaint anything. */
interface Box {
  readonly surface: Surface;
  gesture: Finish | null;
  resized: ResizeObserver | null;
  rows: { files: ProjectFiles; file: string; read: Rows } | null;
  /** The element selected on the canvas at the last render. */
  element: Place | null;
  /** The bar whose fields have the focus. */
  opened: Held | null;
  /** The end and loop the frame is playing with. */
  played: string;
  files: ProjectFiles | null;
  paint: (() => void) | null;
  keys: ((event: KeyboardEvent) => void) | null;
  /** Someone else edited under a drag. */
  outside: (() => void) | null;
}

const emptyBox = (): Box => ({
  element: null,
  files: null,
  gesture: null,
  keys: null,
  opened: null,
  outside: null,
  paint: null,
  played: "",
  resized: null,
  rows: null,
  surface: { end: 0, playhead: null, readout: null, ruler: null, scroller: null, zoom: 1 },
});

/** Keys that drive the playhead; false for any other. */
const playKey = (
  event: KeyboardEvent,
  act: {
    readonly toggle: () => void;
    readonly step: (frames: number) => void;
    readonly seek: (ms: number) => void;
    readonly end: number;
  },
): boolean => {
  if (event.code === "Space") {
    // A held key plays once, not once per repeat.
    if (!event.repeat) {
      act.toggle();
    }
  } else if (event.key === "ArrowLeft") {
    act.step(-1);
  } else if (event.key === "ArrowRight") {
    act.step(1);
  } else if (event.key === "Home") {
    act.seek(0);
  } else if (event.key === "End") {
    act.seek(act.end);
  } else {
    return false;
  }

  return true;
};

/**
 * The timeline takes keys while the focus is in it; elsewhere they are the
 * canvas's. Fields and other buttons keep their own.
 */
const takesKey = (event: KeyboardEvent): boolean => {
  const { target } = event;

  if (
    event.defaultPrevented ||
    event.ctrlKey ||
    event.metaKey ||
    event.altKey ||
    !(target instanceof Element)
  ) {
    return false;
  }

  return (
    target.closest("[data-timeline]") !== null &&
    target.closest("input, textarea, select, [contenteditable]") === null &&
    (event.code !== "Space" || target.closest("button:not([data-bar])") === null)
  );
};

/**
 * A new timing for the held bar, written only if its track is still there as
 * it was: an id counts in source order and may have come to name another.
 */
const retiming = ({ at, row }: Held, timing: Timing): SourceChange => ({
  file: row.file,
  write: (source) => {
    const start = at();
    const id = start === null ? null : trackAt(source, start, row);

    if (id === null) {
      throw new Error(CHANGED);
    }

    return writeTiming(source, id, timing);
  },
});

const holdRow = (onHold: TimelineProps["onHold"], row: Row): Held => ({
  at: onHold(row.file, row.start),
  row,
});

/** Where the dragged bar is drawn: on its own row, wherever it moved to. */
const drawnDrag = (rows: readonly Row[], drag: Drag | null) =>
  drag && {
    key: rowAt(rows, drag.file, drag.at())?.key,
    timing: drag.timing,
    zoom: drag.zoom,
  };

/**
 * A selection made on the canvas wins over a bar picked before it. Edits
 * move the selected element without selecting anew; true when it is another.
 */
const reselected = (
  box: Box,
  selected: ElementRef | null,
  onHold: TimelineProps["onHold"],
): boolean => {
  if (box.element?.file === selected?.file && box.element?.at() === selected?.start) {
    return false;
  }

  box.element = selected && { at: onHold(selected.file, selected.start), file: selected.file };

  return true;
};

/**
 * Write a field's value for the bar as it was when the field was opened; the
 * next value of an open field is meant for what this one leaves.
 */
const commitField = (
  box: Box,
  held: Held,
  timing: Timing,
  onWrite: TimelineProps["onWrite"],
): string | null => {
  const problem = onWrite(retiming(held, timing));
  box.opened = problem === null ? { at: held.at, row: { ...held.row, ...timing } } : null;

  return problem;
};

/** A press on a bar or its grip: drag it, preview it, write it once. */
const grabBar = (args: {
  readonly event: PointerEvent;
  readonly row: Row;
  readonly mode: "move" | "resize";
  readonly box: Box;
  readonly rows: readonly Row[];
  readonly end: number;
  readonly playback: Playback;
  readonly onHold: TimelineProps["onHold"];
  readonly show: (drag: Drag | null) => void;
  readonly onPreview: TimelineProps["onPreview"];
  readonly onWrite: TimelineProps["onWrite"];
  readonly report: (problem: string | null) => void;
}): void => {
  const { box, end, event, mode, row, show } = args;
  const { surface } = box;

  // Keeps the press from selecting text; focus then has to be given.
  event.preventDefault();

  if (event.currentTarget instanceof HTMLElement) {
    event.currentTarget.closest<HTMLElement>("[data-bar]")?.focus();
  }

  if (row.locked !== undefined) {
    return;
  }

  args.playback.pause();

  const { zoom } = surface;
  const held = holdRow(args.onHold, row);
  let frame = 0;
  let latest: Timing | null = null;

  const preview = (): void => {
    frame = 0;

    if (latest) {
      args.onPreview(retiming(held, latest));
    }
  };

  const finish = (timing: Timing | null, commit: boolean): void => {
    cancelAnimationFrame(frame);
    box.outside = null;
    show(null);

    if (timing === null) {
      return;
    }

    const unchanged =
      (timing.delay ?? row.delay) === row.delay &&
      (timing.duration ?? row.duration) === row.duration;

    const problem = commit && !unchanged ? args.onWrite(retiming(held, timing)) : null;

    if (!commit || unchanged || problem !== null) {
      args.onPreview(null);
    }

    args.report(problem);
  };

  // The frame reloaded with their edit: show the drag on it again, unless
  // the edit took the bar away or retimed it.
  box.outside = () => {
    const source = box.files?.get(row.file);
    const start = held.at();

    if (source === undefined || start === null || trackAt(String(source), start, row) === null) {
      box.gesture?.(false);
      args.report(CHANGED);
    } else {
      preview();
    }
  };

  box.gesture?.(false);
  box.gesture = followBar(event, {
    change: (timing) => {
      latest = timing;
      show({ at: held.at, file: row.file, timing, zoom });
      // One build per painted frame, however fast the pointer moves.
      frame ||= requestAnimationFrame(preview);
    },
    drawnEnd: row.duration === undefined ? Math.max(end, rowStart(row)) : cycleEnd(row),
    finish,
    mode,
    row,
    scroller: surface.scroller,
    targets: snapTargets(args.rows, row.key, args.playback.time(), end),
    zoom,
  });
};

/** What a new render asks of a frame: a new end, a resting page, the drag again. */
const syncFrame = (args: {
  readonly box: Box;
  readonly id: string;
  readonly end: number;
  readonly loop: boolean;
  readonly sequence: boolean;
  readonly playable: boolean;
  readonly playback: Playback;
  readonly dragging: boolean;
  readonly files: ProjectFiles;
}): void => {
  const { box, end, id, loop, playback } = args;
  const playing = untrack(() => playback.playing());
  const run = `${String(end)}:${String(loop)}`;

  // A playing frame keeps its old end until told again.
  if (playing && box.played !== "" && box.played !== run) {
    queueMicrotask(() => playback.play(id, end, loop));
  }

  box.played = playing ? run : "";

  if (args.dragging && box.files !== args.files) {
    queueMicrotask(() => box.outside?.());
  }

  box.files = args.files;

  if (args.playable && !playing) {
    queueMicrotask(() => {
      if (!args.sequence) {
        playback.rest(id, end);
      } else if (playback.time() > end) {
        playback.seek(id, end);
      }
    });
  }
};

interface HeightHandleProps {
  readonly height: number;
  readonly onGrab: (event: PointerEvent) => void;
  readonly onHeight: (height: number) => void;
}

/** The top edge: drag it, or focus it and use the arrows. */
const HeightHandle = ({ height, onGrab, onHeight }: HeightHandleProps) => (
  <div
    {...stylex.attrs(styles.resize)}
    aria-label="Timeline height"
    aria-orientation="horizontal"
    aria-valuemax={maxHeight()}
    aria-valuemin={MIN_HEIGHT}
    aria-valuenow={height}
    onkeydown={(event: KeyboardEvent) => {
      if (event.key === "ArrowUp" || event.key === "ArrowDown") {
        event.preventDefault();
        onHeight(height + (event.key === "ArrowUp" ? 24 : -24));
      }
    }}
    onpointerdown={onGrab}
    role="separator"
    tabindex="0"
  />
);

interface StillProps {
  readonly choosing: boolean;
  readonly duration: number | undefined;
  readonly message: string;
  readonly onChoose: () => void;
  readonly onDuration: (ms: number) => void;
  readonly onPick: (preset: AnimationPreset | null) => void;
  readonly sound: boolean;
  readonly target: Target;
}

/** An artboard where nothing moves: one line and a way to start. */
const Still = (props: StillProps) => (
  <section {...stylex.attrs(styles.root)} aria-label="Timeline" data-timeline="">
    <div {...stylex.attrs(styles.empty)}>
      Nothing on this artboard moves yet.
      {props.sound ? null : (
        <button
          aria-expanded={props.choosing ? "true" : "false"}
          class={animateButton}
          disabled={!props.target.element}
          onclick={props.onChoose}
          type="button"
        >
          Animate
        </button>
      )}
      {props.choosing && !props.sound ? (
        <Presets name={props.target.name} onPick={props.onPick} removable={false} />
      ) : null}
      {props.duration === undefined ? null : (
        <Length duration={props.duration} onDuration={props.onDuration} />
      )}
      <Status message={props.message} />
    </div>
  </section>
);

export const Timeline = (props: TimelineProps) => {
  const { artboard, element, files, playback } = props;
  const stored = atom.lazy(readPrefs, { snapshot: false });
  const prefs = atom(stored(), { snapshot: false });
  const zoom = atom<number | null>(null);
  const laneWidth = atom(0);
  const picked = atom<Place | null>(null);
  const drag = atom<Drag | null>(null);
  const error = atom("");
  const choosing = atom(false);
  const box = atom.lazy<Box>(emptyBox, { snapshot: false })();
  const { surface } = box;

  const keep = (next: Partial<Prefs>): void => {
    const value = { ...prefs(), ...next };
    prefs.set(value);
    savePrefs(value);
  };

  if (box.rows?.files !== files || box.rows.file !== artboard.file) {
    box.rows = { file: artboard.file, files, read: readRows(files, artboard.file) };
  }

  const { names, root, rows } = box.rows.read;
  const sequence = artboard.duration !== undefined;
  const dragged = drag();

  const layout = layoutOf({
    drag: drawnDrag(rows, dragged),
    duration: artboard.duration,
    rows,
    tail: TAIL,
    width: laneWidth() || 600,
    zoom: zoom(),
  });

  const { end } = layout;
  surface.zoom = layout.zoom;
  surface.end = end;

  const selected = element ? { file: element.file, start: element.source.start } : null;

  if (reselected(box, selected, props.onHold) && untrack(() => picked()) !== null) {
    queueMicrotask(() => picked.set(null));
  }

  const choice = picked();

  const target = animationTarget(
    { names, root, rows: layout.rows },
    rowAt(layout.rows, choice?.file, choice?.at()),
    selected,
  );

  const targetSound = targetIsSound(files, target.element);

  const pick = (row: Row): void => {
    picked.set({ at: props.onHold(row.file, row.start), file: row.file });
  };

  const report = (problem: string | null): void => {
    error.set(problem ?? "");
  };

  const retime = (row: Row, timing: Timing): boolean => {
    const problem = commitField(
      box,
      box.opened ?? holdRow(props.onHold, row),
      timing,
      props.onWrite,
    );

    report(problem);

    return problem === null;
  };

  const applyPreset = (preset: AnimationPreset | null): void => {
    const at = target.element;

    if (at) {
      choosing.set(false);
      report(
        props.onWrite({
          file: at.file,
          write: (source) =>
            animate(
              source,
              at.start,
              preset,
              props.tag === undefined ? undefined : { tag: props.tag },
            ).source,
        }),
      );
    }
  };

  const playable = rows.length > 0;
  const loop = sequence && prefs().loop;
  const playing = playback.playing();

  const toggle = (): void => {
    if (playback.playing()) {
      playback.pause();
    } else if (end > 0) {
      playback.play(artboard.id, end, loop);
    }
  };

  const seek = (ms: number): void => {
    playback.seek(artboard.id, Math.round(Math.min(Math.max(ms, 0), end)));
  };

  const step = (frames: number): void => {
    playback.seek(artboard.id, stepFrame(playback.time(), frames, end));
  };

  // With nothing to play the keys stay free for the rest of the editor.
  box.keys = playable
    ? (event) => {
        if (playKey(event, { end, seek, step, toggle })) {
          event.preventDefault();
        }
      }
    : null;

  syncFrame({
    box,
    dragging: dragged !== null,
    end,
    files,
    id: artboard.id,
    loop,
    playable,
    playback,
    sequence,
  });

  const follow = (gesture: Finish): void => {
    box.gesture?.(false);
    box.gesture = gesture;
  };

  const scrub = (event: PointerEvent): void => {
    if (event.button === 0) {
      seek(timeAt(surface, event.clientX));
      follow(followPointer(event, (next) => seek(timeAt(surface, next.clientX))));
    }
  };

  const grab = (event: PointerEvent, row: Row, mode: "move" | "resize"): void => {
    // The grip sits inside its bar, which would start a move.
    event.stopPropagation();

    if (event.button !== 0) {
      return;
    }

    pick(row);
    grabBar({
      box,
      end,
      event,
      mode,
      onHold: props.onHold,
      onPreview: props.onPreview,
      onWrite: props.onWrite,
      playback,
      report,
      row,
      rows,
      show: (next) => drag.set(next),
    });
  };

  const resizeTo = (height: number): void => {
    keep({ height: Math.round(Math.min(Math.max(height, MIN_HEIGHT), maxHeight())) });
  };

  const grow = (event: PointerEvent): void => {
    if (event.button === 0) {
      event.preventDefault();
      const y = event.clientY;
      const { height } = prefs();
      follow(followPointer(event, (next) => resizeTo(height + y - next.clientY)));
    }
  };

  const wheel = (event: WheelEvent): void => {
    const next = wheelRuler(event, surface, layout.span);

    if (next !== null) {
      zoom.set(next);
    }
  };

  // The playhead moves without repainting the timeline.
  box.paint = () => {
    paintPlayhead(
      surface,
      untrack(() => playback.time()),
      untrack(() => playback.playing()),
    );
  };

  watch(playback.time, () => {
    box.paint?.();
  });
  queueMicrotask(() => box.paint?.());

  watch.once(({ signal }) => {
    window.addEventListener(
      "keydown",
      (event: KeyboardEvent) => {
        if (takesKey(event)) {
          box.keys?.(event);
        }
      },
      { signal },
    );

    signal.addEventListener("abort", () => {
      box.gesture?.(false);
      box.resized?.disconnect();
    });
  });

  const measure = (node: HTMLElement | null): void => {
    if (!node || node === surface.scroller) {
      return;
    }

    surface.scroller = node;
    box.resized?.disconnect();
    box.resized = new ResizeObserver(() => {
      laneWidth.set(Math.max(0, node.clientWidth - NAMES));
    });
    box.resized.observe(node);
  };

  const { height, open } = prefs();

  if (!playable) {
    return (
      <Still
        choosing={choosing()}
        duration={artboard.duration}
        message={error()}
        onChoose={() => choosing.set(!choosing())}
        onDuration={props.onDuration}
        onPick={applyPreset}
        sound={targetSound}
        target={target}
      />
    );
  }

  const { current } = target;

  return (
    <section
      {...stylex.attrs(styles.root)}
      aria-label="Timeline"
      data-timeline=""
      style={open ? { height: `${String(Math.min(height, maxHeight()))}px` } : {}}
      // A press anywhere in it gives it the keys.
      tabindex="-1"
    >
      {open ? <HeightHandle height={height} onGrab={grow} onHeight={resizeTo} /> : null}
      <Toolbar
        duration={artboard.duration}
        loop={loop}
        message={error()}
        onDuration={props.onDuration}
        onFit={zoom() === null ? undefined : () => zoom.set(null)}
        onLoop={() => keep({ loop: !loop })}
        onOpen={() => keep({ open: !open })}
        onStep={step}
        onToggle={toggle}
        open={open}
        playing={playing}
        surface={surface}
      />
      {open ? (
        <div {...stylex.attrs(styles.body)}>
          <Lanes
            content={layout.content}
            current={current?.key}
            end={end}
            measure={measure}
            onGrab={grab}
            onPick={pick}
            onScrub={scrub}
            onWheel={wheel}
            rows={layout.rows}
            sequence={sequence}
            surface={surface}
            zoom={layout.zoom}
          />
          <Side
            current={current}
            onHoldRow={(row) => {
              box.opened = holdRow(props.onHold, row);
            }}
            onPick={applyPreset}
            onTiming={retime}
            sound={targetSound}
            target={target}
          />
        </div>
      ) : null}
    </section>
  );
};
