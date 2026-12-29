/**
 * One artboard on the canvas: a live sandboxed frame when in use, a bitmap
 * when idle. The iframe is opaque-origin and script-only; every click into
 * it goes through the overlay and the typed protocol, never the DOM.
 *
 * Each card owns one record of atoms (see cards.ts) and reads only those,
 * plus the zoom and view-only handles. The parent subscribes solely to the
 * list of ids in view, so a picture landing for one board re-renders that
 * card alone — a focused text input is never replaced mid-typing.
 */

import * as stylex from "@stylexjs/stylex";
import type { Artboard, FrameBox, FrameStyle } from "areia/stage";
import { button } from "coatx/button";
import { colors, shadows } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";
import type { AtomHandle } from "ilha";

import { FRAME_CSP, acquireFrameId, frameUrl, releaseFrameId } from "./artboard.ts";
import type { Edge, Gesture, Marks } from "./arrange.ts";
import type { CanvasShot, CardAtoms, ProjectRef, StudioActions, TextDraft } from "./cards.ts";
import { FrameHost, swallowRejection } from "./frames.ts";

export const LABEL_H = 22;

/**
 * Labels stay a constant screen size, so zoomed out each strip costs more
 * world room than the rows leave (at Fit the 22px strip is 220 world
 * units). Below this zoom the strip would paint over the row above, so
 * labels hide and the card gives the room back to the artboard.
 */
export const LABEL_MIN_ZOOM = 0.25;

/**
 * The selection accent: one indigo, on white paper and on both canvas
 * themes. The element outline always sits on the artboard's white paper;
 * the label and the presence outline sit on the canvas, so this shade
 * reads on both the light and the dark canvas.
 */
export const SELECTION = "#6366f1";

/** Static retry class: one string for every card, no per-card component. */
const retryButton = button({ size: "sm", variant: "outline" });

const styles = stylex.create({
  body: {
    // Artboards stay white paper in both themes.
    backgroundColor: "#ffffff",
    boxShadow: shadows.md,
    overflow: "clip",
    position: "relative",
  },
  content: { position: "relative", transformOrigin: "top left" },
  outer: { position: "absolute" },
  dead: {
    alignItems: "center",
    backgroundColor: colors.card,
    color: colors.destructive,
    display: "flex",
    flexDirection: "column",
    fontSize: 14,
    gap: 8,
    height: "100%",
    justifyContent: "center",
    left: 0,
    position: "absolute",
    top: 0,
    width: "100%",
  },
  frame: {
    borderStyle: "none",
    borderWidth: 0,
    display: "block",
    position: "relative",
    transformOrigin: "top left",
  },
  label: {
    color: colors.mutedForeground,
    fontSize: 12,
    fontWeight: 600,
    overflow: "clip",
    padding: "4px 2px",
    textOverflow: "ellipsis",
    userSelect: "none",
    whiteSpace: "nowrap",
  },
  labelSelected: { color: SELECTION },
  outline: {
    borderColor: SELECTION,
    borderStyle: "solid",
    borderWidth: 2,
    boxSizing: "border-box",
    pointerEvents: "none",
    position: "absolute",
    // Above someone else's outline, below the resize handles.
    zIndex: 3,
  },
  overlay: {
    height: "100%",
    left: 0,
    position: "absolute",
    top: 0,
    touchAction: "none",
    userSelect: "none",
    width: "100%",
  },
  presence: {
    borderColor: colors.warning,
    borderStyle: "solid",
    borderWidth: 2,
    boxSizing: "border-box",
    pointerEvents: "none",
    position: "absolute",
    // Below the own-selection outline, so both stay visible on one board.
    zIndex: 2,
  },
  // Someone else's name badge: top right, above the artboard, so it never
  // covers the artboard's own label on the left.
  presenceName: {
    backgroundColor: colors.warning,
    borderRadius: 6,
    color: colors.warningForeground,
    fontSize: 12,
    fontWeight: 700,
    maxWidth: "100%",
    overflow: "clip",
    padding: "2px 6px",
    position: "absolute",
    right: 0,
    textOverflow: "ellipsis",
    top: 0,
    transformOrigin: "top right",
    userSelect: "none",
    whiteSpace: "nowrap",
  },
  shot: { display: "block", height: "100%", width: "100%" },
  sizeLabel: {
    backgroundColor: "#6366f1",
    borderRadius: 4,
    color: "#ffffff",
    fontSize: 11,
    left: 0,
    padding: "1px 6px",
    position: "absolute",
    top: "100%",
    transformOrigin: "top left",
    whiteSpace: "nowrap",
  },
  /** The idle bitmap kept underneath a mounting live frame: the unpainted
   * iframe is transparent, so the picture shows until the frame paints. */
  under: {
    height: "100%",
    left: 0,
    position: "absolute",
    top: 0,
    width: "100%",
  },
  waiting: {
    alignItems: "center",
    backgroundColor: colors.muted,
    color: colors.mutedForeground,
    display: "flex",
    fontSize: 14,
    height: "100%",
    justifyContent: "center",
    left: 0,
    position: "absolute",
    top: 0,
    width: "100%",
  },
});

export interface CardProps {
  readonly id: string;
  readonly actions: StudioActions;
  readonly canvasActions: CanvasActions;
  /** Current canvas zoom: labels and handles stay this big on screen. */
  readonly zoom: AtomHandle<number>;
  readonly project: ProjectRef;
  readonly viewOnly: AtomHandle<boolean>;
}

/** Canvas-owned gestures, stable for the canvas's lifetime. */
export interface CanvasActions {
  readonly dragStart: (id: string, event: PointerEvent) => void;
  readonly resizeStart: (id: string, corner: string, event: PointerEvent) => void;
  readonly pick: (id: string, x: number, y: number) => void;
}

const pointOf = (artboard: Artboard, event: MouseEvent): { x: number; y: number } | null => {
  // Handlers run delegated, so `currentTarget` is not the overlay by the
  // time they run; the target still is.
  const overlay =
    event.target instanceof HTMLElement ? event.target.closest("[data-overlay]") : null;

  if (!overlay) {
    return null;
  }

  const rect = overlay.getBoundingClientRect();

  return {
    x: ((event.clientX - rect.left) / rect.width) * artboard.width,
    y: ((event.clientY - rect.top) / rect.height) * artboard.height,
  };
};

interface LiveProps {
  readonly id: string;
  readonly artboard: Artboard;
  readonly time: number;
  readonly project: ProjectRef;
  readonly actions: StudioActions;
  readonly shot: CanvasShot | null;
}

/**
 * A live frame: boots the sandbox, loads the project, reports its host.
 * The host is born in the ref callback, where the iframe exists for certain;
 * effects can run before refs, so they must not do it. Renders re-invoke the
 * callback with the same node, so repeats are no-ops and only a real unmount
 * (node gone a task later) disposes the host.
 */
const Live = (props: LiveProps) => {
  const { artboard } = props;

  const holder = atom.lazy<{
    frame: HTMLIFrameElement | null;
    host: FrameHost | null;
    id: string | null;
    off: (() => void) | null;
    timer: number;
  }>(() => ({ frame: null, host: null, id: null, off: null, timer: 0 }), {
    snapshot: false,
  });

  const drop = (): void => {
    const state = holder();
    window.clearTimeout(state.timer);
    state.off?.();
    state.off = null;
    // A frame the host retired (wedged or killed) quarantines its
    // hostname instead of recycling it, so the name is not reused
    // before its process is gone.
    const wedged = state.host?.isDead() ?? false;
    state.host?.dispose();
    state.host = null;
    state.frame = null;

    if (state.id !== null) {
      releaseFrameId(state.id, wedged);
      state.id = null;
    }

    props.actions.host(artboard.id, null);
  };

  watch.once(() => () => {
    drop();
  });

  // The idle bitmap stays mounted underneath: a fresh iframe is transparent
  // until it paints, so the artboard never flashes white while its frame
  // boots. The painted frame is opaque and covers the picture on its own.
  const under = props.shot ? <Picture picture={props.shot} under /> : null;

  return (
    <>
      {under}
      <iframe
        {...stylex.attrs(styles.frame)}
        height={artboard.height}
        ref={(element: HTMLIFrameElement | null) => {
          const state = holder();
          window.clearTimeout(state.timer);

          if (element === state.frame) {
            return;
          }

          if (!element) {
            // A repeat with the same node follows in the same task when this
            // is churn; only dispose when the node stays gone.
            state.timer = window.setTimeout(() => {
              if (!holder().frame?.isConnected) {
                drop();
              }
            }, 0);

            return;
          }

          if (state.frame !== null) {
            drop();
          }

          // Its own pool hostname, never allow-same-origin: project code
          // runs opaque-origin, and the hostname earns it its own
          // process. The csp attribute carries the frame policy through a
          // self-navigation the response headers cannot follow.
          const id = state.id ?? acquireFrameId();
          state.id = id;
          element.setAttribute("sandbox", "allow-scripts");
          element.setAttribute("csp", FRAME_CSP);
          element.src = frameUrl(id);
          element.style.width = `${String(artboard.width)}px`;
          element.style.height = `${String(artboard.height)}px`;

          state.frame = element;
          state.host = new FrameHost(element, {
            // The host calls this only when it retires the frame: the
            // document is destroyed, so the card unmounts it. Errors
            // (frame-error, failed loads) keep the frame mounted and only
            // report through onFailed, so the next edit reloads silently.
            onDead: (message) => {
              props.actions.retire(artboard.id);
              props.actions.fail(artboard.id, message);
            },
            onFailed: (message) => {
              props.actions.fail(artboard.id, message);
            },
          });
          // Runtime errors after load arrive as frame-error on the host's
          // inbox: surface them on the artboard like any other death. A
          // same-realm forgery can also raise this overlay on its own card,
          // and Reload recovers.
          state.off = state.host.subscribe((message) => {
            if (message.kind === "frame-error") {
              props.actions.fail(artboard.id, message.message);
            }
          });
          props.actions.host(artboard.id, state.host);

          const { compiled } = props.project.current;

          if (compiled) {
            const { host } = state;
            // Its pictures still load, or it brings more than its frame
            // holds: stay on the waiting card until the arrival reloads.
            const framed = props.project.current.assetsFor(artboard.file);

            if (framed.over !== null || !framed.complete) {
              return;
            }

            // The only load starter: the host loop converges on the newest
            // want, so a racing edit can never lose its reload. Failures
            // surface through onFailed; the promise only lands here.
            host
              .want({
                artboard,
                assets: framed.assets,
                compiled,
                // Pool frames photograph: they never host an editor, so
                // they never hide an element.
                conceal: null,
                time: props.time,
              })
              .catch(swallowRejection);
          }
        }}
        title={artboard.name}
        width={artboard.width}
      />
    </>
  );
};

const corners = ["nw", "ne", "sw", "se"] as const;

/** Element handles: the edge, where on the box it sits, and its cursor. */
const edges = [
  ["e", 1, 0.5, "ew-resize"],
  ["s", 0.5, 1, "ns-resize"],
  ["se", 1, 1, "nwse-resize"],
] as const;

/** The artboard's on-screen rectangle, under whatever was pressed. */
const surfaceOf = (event: Event): DOMRect | null =>
  event.target instanceof HTMLElement
    ? (event.target
        .closest("[data-artboard]")
        ?.querySelector("[data-overlay]")
        ?.getBoundingClientRect() ?? null)
    : null;

interface BodyProps extends LiveProps {
  readonly live: boolean;
  readonly retired: boolean;
}

/** What the artboard body shows: a live frame, a bitmap, or a placeholder. */
const Body = (props: BodyProps) => {
  // A retired frame unmounts: its document is already destroyed, and
  // dropping the iframe lets its process go away and frees its hostname
  // for reuse. Reload remounts a fresh frame; an errored (not retired)
  // frame stays mounted so the next edit reloads it silently.
  if (props.live && !props.retired) {
    return <Live {...props} />;
  }

  if (props.shot) {
    return <Picture picture={props.shot} />;
  }

  return <div {...stylex.attrs(styles.waiting)}>Warming up…</div>;
};

/**
 * First available family in the stack, else its generic: a project font
 * missing from the editor document falls back instead of vanishing.
 * Every name is set through the style property, never as raw CSS.
 */
const familyOf = (stack: string): string => {
  const names = stack
    .split(",")
    .map((name) => name.trim().replaceAll(/^["']|["']$/gu, ""))
    .filter((name) => name !== "");

  for (const name of names) {
    try {
      if (document.fonts?.check(`16px "${name.replaceAll('"', "")}"`) === true) {
        return name;
      }
    } catch {
      break;
    }
  }

  const generic = names.find((name) =>
    /^(?:serif|sans-serif|monospace|cursive|fantasy|system-ui|ui-serif|ui-sans-serif|ui-monospace)$/u.test(
      name.toLowerCase(),
    ),
  );

  return generic ?? "sans-serif";
};

/** Grow the overlay with its text: one line or a paragraph, never a scrollbar. */
const fitText = (element: HTMLTextAreaElement): void => {
  element.style.height = "auto";
  element.style.height = `${String(element.scrollHeight)}px`;
};

/** Text fields that already hold their first text. */
const filled = new WeakSet<HTMLTextAreaElement>();

// The frame hid its own copy, so this is the only visible text: every
// field below copies the measured style, at the measured box, with no
// border, padding or outline of its own. The card's selection outline
// stays the single outline around the edit.
const overlayText = (style: FrameStyle | null) => {
  if (!style) {
    return {
      color: "inherit",
      fontFamily: "inherit",
      fontStyle: "normal",
      fontWeight: "normal",
      letterSpacing: "0px",
      lineHeight: "normal",
      textAlign: "left",
    };
  }

  const align = style.textAlign;

  return {
    color: style.color,
    fontFamily: familyOf(style.fontFamily),
    fontStyle: style.fontStyle,
    fontWeight: style.fontWeight,
    letterSpacing: `${String(style.letterSpacing)}px`,
    lineHeight: `${String(style.lineHeight)}px`,
    textAlign: align === "center" || align === "right" || align === "justify" ? align : "left",
  };
};

const overlayGeometry = (box: FrameBox, style: FrameStyle | null) => ({
  fontSize: `${String(style?.fontSize ?? Math.max(12, box.height))}px`,
  left: `${String(box.x)}px`,
  minHeight: `${String(box.height)}px`,
  paddingBottom: `${String(style?.paddingBottom ?? 0)}px`,
  paddingLeft: `${String(style?.paddingLeft ?? 0)}px`,
  paddingRight: `${String(style?.paddingRight ?? 0)}px`,
  paddingTop: `${String(style?.paddingTop ?? 0)}px`,
  top: `${String(box.y)}px`,
  width: `${String(box.width)}px`,
});

const overlayStyle = (box: FrameBox, style: FrameStyle | null) => ({
  backgroundColor: "transparent",
  border: "0",
  boxSizing: "border-box",
  display: "block",
  margin: "0",
  outline: "none",
  overflow: "hidden",
  position: "absolute",
  resize: "none",
  whiteSpace: "pre-wrap",
  zIndex: "2",
  ...overlayText(style),
  ...overlayGeometry(box, style),
});

const TextOverlay = (props: {
  id: string;
  text: AtomHandle<TextDraft | null>;
  actions: StudioActions;
}) => {
  const draft = props.text();

  if (!draft) {
    return null;
  }

  const { box, style, value } = draft;

  return (
    <textarea
      data-text-overlay=""
      onblur={(event: FocusEvent) => {
        // A blur commits any typed text; an untouched draft writes nothing.
        props.actions.commitText(
          props.id,
          // SAFETY: the blur target is the textarea this handler is bound to.
          (event.target as HTMLTextAreaElement | null)?.value ?? "",
        );
      }}
      oninput={(event: Event) => {
        // SAFETY: the input target is the textarea this handler is bound to.
        const element = event.target as HTMLTextAreaElement | null;

        if (element) {
          props.actions.editDraft(props.id, element.value);
          fitText(element);
        }
      }}
      onkeydown={(event: KeyboardEvent) => {
        if (event.key === "Enter" && !event.shiftKey) {
          event.preventDefault();
          props.actions.commitText(
            props.id,
            // SAFETY: the keydown target is the textarea this handler is bound to.
            (event.target as HTMLTextAreaElement | null)?.value ?? "",
          );
        } else if (event.key === "Escape") {
          event.preventDefault();
          props.actions.cancelText(props.id);
        }
      }}
      onpointerdown={(event: PointerEvent) => event.stopPropagation()}
      onpointerup={(event: PointerEvent) => event.stopPropagation()}
      ref={(element: HTMLTextAreaElement | null) => {
        // Renders call this again with the same element, and by then it
        // holds what the person typed.
        if (!element || filled.has(element)) {
          return;
        }

        filled.add(element);
        element.value = value;
        fitText(element);
        // The canvas is the scroller: a browser scroll here would pan it.
        element.focus({ preventScroll: true });
        element.select();
      }}
      // Emptied text can measure as nothing, too narrow to type into.
      style={{ ...overlayStyle(box, style), ...(draft.base === "" ? { minWidth: "12em" } : null) }}
    />
  );
};

/**
 * Shows an idle picture. The canvas belongs to the studio, which keeps it
 * while the card is off-screen; the card only takes it into the page.
 */
const Picture = (props: { picture: CanvasShot; under?: boolean }) => (
  <div
    {...stylex.attrs(styles.shot, props.under && styles.under)}
    ref={(element: HTMLElement | null) => {
      const { canvas } = props.picture;

      // Renders call this again with the same element.
      if (element && element.firstChild !== canvas) {
        element.replaceChildren(canvas);
      }
    }}
  />
);

interface ElementMarksProps {
  /** The selected element's box, in artboard pixels. */
  readonly box: FrameBox | null;
  readonly hover: FrameBox | null;
  readonly marks: Marks | null;
  /** Offer resize handles on the selection. */
  readonly handles: boolean;
  /** One screen pixel in world units. */
  readonly counter: number;
  readonly labelWorld: number;
  readonly onGrab: (edge: Edge, event: PointerEvent) => void;
}

/** What the canvas draws over an artboard's elements. */
const ElementMarks = (props: ElementMarksProps) => {
  const { box, hover, marks, counter, labelWorld } = props;

  const at = (area: FrameBox, grow: number) => ({
    height: `${String(area.height + grow * 2)}px`,
    left: `${String(area.x - grow)}px`,
    top: `${String(labelWorld + area.y - grow)}px`,
    width: `${String(area.width + grow * 2)}px`,
  });

  return (
    <>
      {box ? (
        <div
          {...stylex.attrs(styles.outline)}
          data-selection=""
          style={{ borderWidth: `${String(2 * counter)}px`, ...at(box, 3 * counter) }}
        />
      ) : null}
      {box && props.handles
        ? edges.map(([edge, fx, fy, cursor]) => (
            <div
              data-handle-edge={edge}
              key={edge}
              onpointerdown={(event: PointerEvent) => {
                event.stopPropagation();
                props.onGrab(edge, event);
              }}
              style={{
                backgroundColor: "#ffffff",
                borderColor: SELECTION,
                borderStyle: "solid",
                borderWidth: `${String(1.5 * counter)}px`,
                boxSizing: "border-box",
                cursor,
                height: `${String(9 * counter)}px`,
                left: `${String(box.x + box.width * fx - 4.5 * counter)}px`,
                position: "absolute",
                top: `${String(labelWorld + box.y + box.height * fy - 4.5 * counter)}px`,
                width: `${String(9 * counter)}px`,
                zIndex: "5",
              }}
            />
          ))
        : null}
      {hover && !marks ? (
        <div
          {...stylex.attrs(styles.outline)}
          data-hover=""
          style={{
            borderStyle: "dashed",
            borderWidth: `${String(1.5 * counter)}px`,
            ...at(hover, 0),
          }}
        />
      ) : null}
      {marks?.ghost ? (
        <div
          {...stylex.attrs(styles.outline)}
          data-ghost=""
          style={{
            borderStyle: "dashed",
            borderWidth: `${String(1.5 * counter)}px`,
            ...at(marks.ghost, 0),
          }}
        >
          {marks.label === undefined ? null : (
            <span
              {...stylex.attrs(styles.sizeLabel)}
              style={{ transform: `scale(${String(counter)})` }}
            >
              {marks.label}
            </span>
          )}
        </div>
      ) : null}
      {marks?.drop ? (
        <div
          data-drop-line=""
          style={{
            backgroundColor: SELECTION,
            height: `${String(Math.max(marks.drop.height, 3 * counter))}px`,
            left: `${String(marks.drop.x)}px`,
            pointerEvents: "none",
            position: "absolute",
            top: `${String(labelWorld + marks.drop.y)}px`,
            width: `${String(Math.max(marks.drop.width, 3 * counter))}px`,
            zIndex: "4",
          }}
        />
      ) : null}
    </>
  );
};

export const ArtboardCard = (props: CardProps) => {
  const { actions, id } = props;

  // One record of atoms per artboard, seeded from the plain record. The
  // calls stay flat and unconditional, so the fiber's slots never drift;
  // the first render's seeds win and later renders reuse the same handles.
  const seed = actions.seedOf(id);
  const artboardA = atom(seed.artboard, { snapshot: false });
  const shotA = atom<CanvasShot | null>(seed.shot, { snapshot: false });
  const boxA = atom<FrameBox | null>(seed.box, { snapshot: false });
  const hoverA = atom<FrameBox | null>(seed.hover, { snapshot: false });
  const marksA = atom<Marks | null>(seed.marks, { snapshot: false });
  const resizableA = atom(seed.resizable, { snapshot: false });

  // The drag in progress, so its release is not read as a click.
  const gesture = atom.lazy<{ current: Gesture | null }>(() => ({ current: null }), {
    snapshot: false,
  });

  const deadA = atom<string | null>(seed.dead, { snapshot: false });
  const retiredA = atom(seed.retired, { snapshot: false });
  const liveA = atom(seed.live, { snapshot: false });
  const selectedA = atom(seed.selected, { snapshot: false });
  const hoveredA = atom(seed.hovered, { snapshot: false });
  // Files from the computer hover here: the dashed line says they land here.
  const dropA = atom(false, { snapshot: false });
  const presenceA = atom(seed.presence, { snapshot: false });
  const timeA = atom(seed.time, { snapshot: false });
  const textA = atom<TextDraft | null>(seed.text, { snapshot: false });

  const handles: CardAtoms = {
    artboard: artboardA,
    box: boxA,
    dead: deadA,
    hover: hoverA,
    marks: marksA,
    resizable: resizableA,
    hovered: hoveredA,
    live: liveA,
    presence: presenceA,
    retired: retiredA,
    selected: selectedA,
    shot: shotA,
    text: textA,
    time: timeA,
  };

  actions.mount(id, handles);
  actions.noteRender(id);

  watch.once(({ signal }) => {
    signal.addEventListener("abort", () => {
      actions.unmount(id);
    });
  });

  const artboard = artboardA();
  const shot = shotA();
  const box = boxA();
  const hover = hoverA();
  const marks = marksA();
  const resizable = resizableA();
  const dead = deadA();
  const retired = retiredA();
  const live = liveA();
  const selected = selectedA();
  const guest = presenceA();
  const time = timeA();
  const draft = textA();
  const zoom = props.zoom();
  const viewOnly = props.viewOnly();
  const dropping = dropA();

  // The canvas layer owns the zoom transform, so the card lays out in world
  // units. Chrome (label, handles, outline) counter-scales to stay constant
  // on screen.
  const showLabel = zoom >= LABEL_MIN_ZOOM;
  const labelWorld = showLabel ? LABEL_H / zoom : 0;
  const counter = 1 / zoom;

  return (
    <div
      {...stylex.attrs(styles.outer)}
      data-artboard={artboard.id}
      ondragleave={() => dropA.set(false)}
      ondragend={() => dropA.set(false)}
      ondragover={(event: DragEvent) => {
        if (!viewOnly && [...(event.dataTransfer?.types ?? [])].includes("Files")) {
          event.preventDefault();
          event.stopPropagation();
          dropA.set(true);
        }
      }}
      ondrop={(event: DragEvent) => {
        event.preventDefault();
        event.stopPropagation();
        dropA.set(false);

        if (!viewOnly && event.dataTransfer) {
          actions.dropFiles(artboard.id, [...event.dataTransfer.files]);
        }
      }}
      onpointerenter={() => actions.hover(artboard.id)}
      onpointerleave={() => actions.hover(null)}
      style={{
        height: `${String(labelWorld + artboard.height)}px`,
        left: `${String(artboard.x)}px`,
        top: `${String(artboard.y)}px`,
        width: `${String(artboard.width)}px`,
      }}
    >
      {dropping && !viewOnly ? (
        <div
          {...stylex.attrs(styles.outline)}
          data-drop=""
          style={{
            borderStyle: "dashed",
            borderWidth: `${String(2 * counter)}px`,
            height: `${String(labelWorld + artboard.height + 12 * counter)}px`,
            left: `${String(-6 * counter)}px`,
            top: `${String(-6 * counter)}px`,
            width: `${String(artboard.width + 12 * counter)}px`,
          }}
        />
      ) : null}
      <div
        data-handle=""
        onpointerdown={(event: PointerEvent) => {
          if (!viewOnly) {
            props.canvasActions.dragStart(artboard.id, event);
          }
        }}
        style={{ height: `${String(labelWorld)}px`, overflow: "clip" }}
      >
        {showLabel ? (
          <div
            {...stylex.attrs(styles.label, selected && styles.labelSelected)}
            style={{
              height: `${String(LABEL_H)}px`,
              transform: `scale(${String(counter)})`,
              transformOrigin: "top left",
              width: `${String(artboard.width * zoom)}px`,
            }}
          >
            {artboard.name}
            {artboard.path ? ` · ${artboard.path}` : ""}
            {artboard.duration ? ` · ${String(artboard.duration)} ms` : ""}
          </div>
        ) : null}
      </div>
      <div
        {...stylex.attrs(styles.body)}
        style={{
          height: `${String(artboard.height)}px`,
          width: `${String(artboard.width)}px`,
        }}
      >
        <div
          {...stylex.attrs(styles.content)}
          style={{
            height: `${String(artboard.height)}px`,
            width: `${String(artboard.width)}px`,
          }}
        >
          <Body
            actions={actions}
            artboard={artboard}
            id={id}
            live={live}
            project={props.project}
            retired={retired}
            shot={shot}
            time={time}
          />
          <div
            {...stylex.attrs(styles.overlay)}
            data-overlay=""
            ondblclick={(event: MouseEvent) => {
              if (viewOnly || !live || !selected) {
                return;
              }

              const point = pointOf(artboard, event);

              if (point) {
                actions.openText(artboard.id, point.x, point.y);
              }
            }}
            onpointerdown={(event: PointerEvent) => {
              gesture().current = null;

              if (viewOnly || event.button !== 0) {
                return;
              }

              if (!selected) {
                props.canvasActions.dragStart(artboard.id, event);

                return;
              }

              const point = pointOf(artboard, event);

              const inside =
                live &&
                box !== null &&
                point !== null &&
                point.x >= box.x &&
                point.x <= box.x + box.width &&
                point.y >= box.y &&
                point.y <= box.y + box.height;

              const surface = surfaceOf(event);

              if (inside && surface) {
                gesture().current = actions.grabElement(artboard.id, event, surface);
              }
            }}
            onpointerup={(event: MouseEvent) => {
              if (viewOnly || !live || gesture().current?.moved() === true) {
                return;
              }

              const point = pointOf(artboard, event);

              if (point) {
                actions.pick(artboard.id, point.x, point.y);
              }
            }}
          ></div>
          {draft && selected && !viewOnly ? (
            <TextOverlay actions={actions} id={id} text={textA} />
          ) : null}
        </div>
        {dead ? (
          <div {...stylex.attrs(styles.dead)}>
            <span>{dead}</span>
            <button
              class={retryButton}
              onpointerdown={(event: PointerEvent) => event.stopPropagation()}
              onclick={() => actions.retry(artboard.id)}
              type="button"
            >
              Reload artboard
            </button>
          </div>
        ) : null}
        {selected && !viewOnly
          ? corners.map((corner) => (
              <div
                data-resize={corner}
                key={corner}
                onpointerdown={(event: PointerEvent) =>
                  props.canvasActions.resizeStart(artboard.id, corner, event)
                }
                style={{
                  cursor: `${corner}-resize`,
                  height: `${String(12 * counter)}px`,
                  position: "absolute",
                  width: `${String(12 * counter)}px`,
                  // Handles draw above the own-selection outline and
                  // someone else's presence outline alike.
                  zIndex: "4",
                  ...(corner.includes("n")
                    ? { top: `${String(-6 * counter)}px` }
                    : { bottom: `${String(-6 * counter)}px` }),
                  ...(corner.includes("w")
                    ? { left: `${String(-6 * counter)}px` }
                    : { right: `${String(-6 * counter)}px` }),
                }}
              >
                <div
                  style={{
                    backgroundColor: SELECTION,
                    height: "12px",
                    transform: `scale(${String(counter)})`,
                    transformOrigin: "top left",
                    width: "12px",
                  }}
                />
              </div>
            ))
          : null}
      </div>
      <ElementMarks
        box={selected ? box : null}
        counter={counter}
        handles={live && resizable && !viewOnly && !draft}
        hover={hover}
        labelWorld={labelWorld}
        marks={marks}
        onGrab={(edge, event) => {
          const surface = surfaceOf(event);

          if (surface) {
            gesture().current = actions.grabHandle(artboard.id, edge, event, surface);
          }
        }}
      />
      {guest ? (
        <div
          {...stylex.attrs(styles.presence)}
          data-presence={guest}
          style={{
            borderWidth: `${String(2 * counter)}px`,
            height: `${String(labelWorld + artboard.height + 12 * counter)}px`,
            left: `${String(-6 * counter)}px`,
            top: `${String(-6 * counter)}px`,
            width: `${String(artboard.width + 12 * counter)}px`,
          }}
        >
          <span
            {...stylex.attrs(styles.presenceName)}
            style={{ transform: `scale(${String(counter)})` }}
          >
            {guest}
          </span>
        </div>
      ) : null}
    </div>
  );
};
