/**
 * The ruler, one lane per bar and the playhead. The playhead moves through
 * `paintPlayhead`, never through a render.
 */
import * as stylex from "@stylexjs/stylex";
import { colors } from "coatx/tokens.stylex";
import { Lock } from "lucide";

import { Icon } from "../icon.tsx";
import {
  clampZoom,
  cycleEnd,
  formatSeconds,
  rowEnd,
  rowStart,
  tickStep,
  zoomScroll,
} from "./model.ts";
import type { Row } from "./model.ts";

/** The names column, and the room kept free after the last bar. */
export const NAMES = 180;
export const TAIL = 32;

/** The elements the playhead is painted on, and the scale they share. */
export interface Surface {
  scroller: HTMLElement | null;
  ruler: HTMLElement | null;
  playhead: HTMLElement | null;
  readout: HTMLElement | null;
  /** Pixels per ms, and where the clock ends, as last rendered. */
  zoom: number;
  end: number;
}

export const paintPlayhead = (surface: Surface, time: number, playing: boolean): void => {
  const { end, playhead, readout, ruler, scroller, zoom } = surface;
  const x = time * zoom;

  if (playhead) {
    playhead.style.transform = `translateX(${String(NAMES + x)}px)`;
  }

  if (readout) {
    readout.textContent = `${formatSeconds(time)} / ${formatSeconds(end)}`;
  }

  ruler?.setAttribute("aria-valuenow", String(Math.round(time)));
  ruler?.setAttribute("aria-valuetext", formatSeconds(time));

  // Keep a playing playhead in view.
  if (
    scroller &&
    playing &&
    (x < scroller.scrollLeft || x > scroller.scrollLeft + scroller.clientWidth - NAMES)
  ) {
    scroller.scrollLeft = Math.max(0, x - TAIL);
  }
};

/** The time under a pointer on the ruler. */
export const timeAt = ({ ruler, zoom }: Surface, clientX: number): number =>
  ruler ? (clientX - ruler.getBoundingClientRect().left) / zoom : 0;

/**
 * Ctrl and the wheel zoom around the pointer; Shift scrolls sideways. Returns
 * the new scale when it changed.
 */
export const wheelRuler = (event: WheelEvent, surface: Surface, span: number): number | null => {
  const { scroller } = surface;

  if (!scroller) {
    return null;
  }

  if (event.shiftKey && !event.ctrlKey && !event.metaKey) {
    event.preventDefault();
    scroller.scrollLeft += event.deltaX || event.deltaY;
  }

  if (!event.ctrlKey && !event.metaKey) {
    return null;
  }

  event.preventDefault();
  const pointer = event.clientX - scroller.getBoundingClientRect().left - NAMES;
  const next = clampZoom(surface.zoom * Math.exp(-event.deltaY / 300), span);
  const scroll = zoomScroll(pointer, scroller.scrollLeft, surface.zoom, next);
  surface.zoom = next;

  // Once the ruler has its new width.
  requestAnimationFrame(() => {
    scroller.scrollLeft = scroll;
  });

  return next;
};

const styles = stylex.create({
  bar: {
    backgroundColor: colors.info,
    borderRadius: 4,
    borderStyle: "none",
    boxSizing: "border-box",
    cursor: "grab",
    height: 16,
    minWidth: 6,
    outlineColor: colors.ring,
    outlineOffset: 2,
    outlineStyle: { ":focus-visible": "solid", default: "none" },
    outlineWidth: 2,
    padding: 0,
    position: "absolute",
    top: 6,
    touchAction: "none",
  },
  barClip: { backgroundColor: colors.chart2 },
  barLocked: { cursor: "default", opacity: 0.45 },
  barOpen: { maskImage: "linear-gradient(90deg, #000 60%, transparent)" },
  barPicked: { outlineStyle: "solid" },
  barSound: { backgroundColor: colors.chart4 },
  grip: {
    cursor: "ew-resize",
    height: "100%",
    position: "absolute",
    right: -3,
    top: 0,
    width: 9,
  },
  head: {
    alignItems: "center",
    backgroundColor: colors.card,
    borderRightColor: colors.border,
    borderRightStyle: "solid",
    borderRightWidth: 1,
    boxSizing: "border-box",
    display: "flex",
    flexShrink: 0,
    gap: 4,
    left: 0,
    overflow: "hidden",
    paddingInline: 8,
    position: "sticky",
    whiteSpace: "nowrap",
    width: NAMES,
    zIndex: 2,
  },
  lane: { flexGrow: 1, position: "relative" },
  kind: {
    color: colors.mutedForeground,
    flexShrink: 0,
    fontSize: 11,
    marginLeft: "auto",
  },
  name: { overflow: "hidden", textOverflow: "ellipsis" },
  past: {
    backgroundColor: colors.muted,
    bottom: 0,
    opacity: 0.5,
    pointerEvents: "none",
    position: "absolute",
    right: 0,
    top: 24,
  },
  playhead: {
    backgroundColor: colors.destructive,
    bottom: 0,
    left: 0,
    pointerEvents: "none",
    position: "absolute",
    top: 0,
    width: 1,
    zIndex: 1,
  },
  repeats: {
    backgroundColor: colors.info,
    borderRadius: 4,
    height: 16,
    maskImage: "linear-gradient(90deg, #000, transparent)",
    opacity: 0.3,
    position: "absolute",
    top: 6,
  },
  row: { display: "flex", height: 28 },
  ruler: {
    backgroundColor: colors.card,
    borderBottomColor: colors.border,
    borderBottomStyle: "solid",
    borderBottomWidth: 1,
    display: "flex",
    height: 24,
    position: "sticky",
    top: 0,
    zIndex: 3,
  },
  scale: {
    cursor: "text",
    flexGrow: 1,
    outlineColor: colors.ring,
    outlineOffset: -2,
    outlineStyle: { ":focus-visible": "solid", default: "none" },
    outlineWidth: 2,
    overflow: "hidden",
    position: "relative",
    touchAction: "none",
    userSelect: "none",
  },
  scroller: { flexGrow: 1, minWidth: 0, overflow: "auto" },
  tick: {
    borderLeftColor: colors.border,
    borderLeftStyle: "solid",
    borderLeftWidth: 1,
    color: colors.mutedForeground,
    fontSize: 11,
    height: "100%",
    paddingLeft: 3,
    position: "absolute",
    top: 0,
    whiteSpace: "nowrap",
  },
});

interface LaneProps {
  readonly end: number;
  readonly onGrab: (event: PointerEvent, row: Row, mode: "move" | "resize") => void;
  readonly onPick: (row: Row) => void;
  readonly picked: boolean;
  readonly row: Row;
  /** Where the lane's content stops, in ms. */
  readonly until: number;
  readonly zoom: number;
}

const Lane = ({ end, onGrab, onPick, picked, row, until, zoom }: LaneProps) => {
  const start = rowStart(row);
  const endless = row.duration === undefined;
  const lasts = row.duration ?? Math.max(0, end - start);
  const repeated = Math.min(rowEnd(row), until) - cycleEnd(row);
  const locked = row.locked !== undefined;

  const length = endless ? "stays to the end" : `lasts ${formatSeconds(lasts)}`;

  return (
    <div {...stylex.attrs(styles.row)} data-row={row.key}>
      <div {...stylex.attrs(styles.head)} title={`${row.name} · ${row.detail} · ${row.file}`}>
        {locked ? <Icon icon={Lock} /> : null}
        <span {...stylex.attrs(styles.name)}>{row.name}</span>
        <span {...stylex.attrs(styles.kind)}>{row.detail}</span>
      </div>
      <div {...stylex.attrs(styles.lane)}>
        {!endless && repeated > 0 ? (
          <span
            {...stylex.attrs(styles.repeats)}
            style={{
              left: `${String(cycleEnd(row) * zoom)}px`,
              width: `${String(repeated * zoom)}px`,
            }}
          />
        ) : null}
        <button
          {...stylex.attrs(
            styles.bar,
            row.kind === "clip" && styles.barClip,
            row.kind === "audio" && styles.barSound,
            endless && styles.barOpen,
            locked && styles.barLocked,
            picked && styles.barPicked,
          )}
          aria-label={`${row.name}: starts at ${formatSeconds(start)}, ${length}${locked ? ", locked" : ""}`}
          aria-pressed={picked ? "true" : "false"}
          data-bar=""
          // Keyboard only: a press already picked, and after an edit landed
          // mid-drag this node may stand for another bar by release.
          onclick={(event: MouseEvent) => {
            if (event.detail === 0) {
              onPick(row);
            }
          }}
          onpointerdown={(event: PointerEvent) => onGrab(event, row, "move")}
          style={{ left: `${String(start * zoom)}px`, width: `${String(lasts * zoom)}px` }}
          type="button"
        >
          {locked ? null : (
            <span
              {...stylex.attrs(styles.grip)}
              data-grip=""
              onpointerdown={(event: PointerEvent) => onGrab(event, row, "resize")}
            />
          )}
        </button>
      </div>
    </div>
  );
};

export interface LanesProps {
  /** Ruler width in pixels, names column aside. */
  readonly content: number;
  readonly current: string | undefined;
  readonly end: number;
  readonly measure: (node: HTMLElement | null) => void;
  readonly onGrab: LaneProps["onGrab"];
  readonly onPick: LaneProps["onPick"];
  readonly onScrub: (event: PointerEvent) => void;
  readonly onWheel: (event: WheelEvent) => void;
  readonly rows: readonly Row[];
  /** A sequence shades what lies past its end. */
  readonly sequence: boolean;
  readonly surface: Surface;
  readonly zoom: number;
}

export const Lanes = (props: LanesProps) => {
  const { content, end, surface, zoom } = props;
  const every = tickStep(zoom);

  const ticks = Array.from(
    { length: Math.ceil(content / zoom / every) },
    (_, index) => index * every,
  );

  return (
    <div
      {...stylex.attrs(styles.scroller)}
      data-lanes=""
      onwheel={props.onWheel}
      ref={props.measure}
    >
      <div style={{ position: "relative", width: `${String(NAMES + content)}px` }}>
        <div {...stylex.attrs(styles.ruler)}>
          <div {...stylex.attrs(styles.head)} />
          <div
            {...stylex.attrs(styles.scale)}
            aria-label="Playhead"
            aria-valuemax={Math.round(end)}
            aria-valuemin={0}
            onpointerdown={props.onScrub}
            ref={(node: HTMLElement | null) => {
              surface.ruler = node;
            }}
            role="slider"
            tabindex="0"
          >
            {ticks.map((time) => (
              <span
                {...stylex.attrs(styles.tick)}
                key={String(time)}
                style={{ left: `${String(time * zoom)}px` }}
              >
                {Number((time / 1000).toFixed(3))}s
              </span>
            ))}
          </div>
        </div>
        {props.rows.map((row) => (
          <Lane
            end={end}
            key={row.key}
            onGrab={props.onGrab}
            onPick={props.onPick}
            picked={props.current === row.key}
            row={row}
            until={content / zoom}
            zoom={zoom}
          />
        ))}
        {props.sequence && content > end * zoom ? (
          <div {...stylex.attrs(styles.past)} style={{ left: `${String(NAMES + end * zoom)}px` }} />
        ) : null}
        <div
          {...stylex.attrs(styles.playhead)}
          data-playhead=""
          ref={(node: HTMLElement | null) => {
            surface.playhead = node;
          }}
        />
      </div>
    </div>
  );
};
