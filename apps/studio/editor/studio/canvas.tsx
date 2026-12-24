/**
 * The infinite canvas: wheel/trackpad pan, pinch and ctrl+wheel zoom at the
 * pointer (10%–400%), space+drag, zoom to fit. Fit goes as low as the
 * content needs; artboards carry a name label, selection, drag to move,
 * corner resize and cheap edge snapping.
 *
 * Only the artboards in visible world-grid cells are in the DOM (plus the
 * pinned ones: selected, dragged, resized, edited). Two framework-free
 * `@tanstack/virtual-core` Virtualizers, one per axis, track the visible
 * cell ranges over a uniform 1024-unit grid; the canvas pans by transform,
 * so the observers are fed from the pan/zoom atoms and the room size, with
 * no scroll container. Pan and zoom move one transformed layer, and the list
 * re-renders only when the visible set changes.
 *
 * The canvas subscribes only to the visible id list (plus zoom and theme
 * for its own toolbar). Every card reads its own record of atoms, so a
 * picture landing for one board re-renders that card alone.
 */

import * as stylex from "@stylexjs/stylex";
import { Virtualizer } from "@tanstack/virtual-core";
import type { Artboard } from "areia/stage";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { atom, untrack, watch } from "ilha";
import type { AtomHandle } from "ilha";
import { Minus, Plus } from "lucide";

import { Icon } from "../icon.tsx";
import { ArtboardCard, LABEL_H, LABEL_MIN_ZOOM } from "./card.tsx";
import type { CanvasActions } from "./card.tsx";
import type { CardStore, ProjectRef, StudioActions } from "./cards.ts";
import { CELL, emptyGridState, idsInCells, updateGrid } from "./grid.ts";
import type { GridState } from "./grid.ts";

const MIN_ZOOM = 0.1;
const MAX_ZOOM = 4;

const clampZoom = (zoom: number): number => Math.min(MAX_ZOOM, Math.max(MIN_ZOOM, zoom));

/** Static zoom classes: one string each, no per-card component. */
const zoomIconButton = button({ size: "iconSm", variant: "outline" });
const zoomWideButton = button({ size: "sm", variant: "outline" });

const styles = stylex.create({
  artboard: { position: "absolute", transformOrigin: "top left" },
  empty: { color: colors.mutedForeground, fontSize: 14 },
  layer: { left: 0, position: "absolute", top: 0, transformOrigin: "0 0" },
  root: {
    // One dotted canvas for both themes: the tokens flip with the theme
    // class on <html>, so no dark prop reaches the cards or the toolbar.
    backgroundColor: colors.muted,
    backgroundImage: `radial-gradient(${colors.border} 1px, transparent 1px)`,
    backgroundSize: "24px 24px",
    height: "100%",
    overflow: "clip",
    position: "relative",
    width: "100%",
  },
  // Bottom left: the first row's labels live at the top, and the zoom
  // controls must never cover them on open.
  toolbar: {
    bottom: 12,
    display: "flex",
    gap: 8,
    left: 12,
    position: "absolute",
    zIndex: 10,
  },
  viewport: { height: "100%", position: "absolute", width: "100%" },
});

export interface CanvasProps {
  readonly artboards: readonly Artboard[];
  readonly cards: CardStore;
  readonly actions: StudioActions;
  readonly viewOnly: AtomHandle<boolean>;
  readonly zoom: AtomHandle<number>;
  readonly pan: AtomHandle<{ x: number; y: number }>;
  /** Skip virtualization and render every artboard: benchmark comparison. */
  readonly flat?: boolean;
  /** Plain selection and edit pins: the canvas re-renders only for these. */
  readonly selected: string | null;
  readonly pinned: ReadonlySet<string>;
  readonly project: ProjectRef;
}

interface Drag {
  readonly kind: "pan" | "artboard" | "resize";
  readonly id?: string;
  readonly corner?: string;
  readonly startX: number;
  readonly startY: number;
  readonly panX: number;
  readonly panY: number;
  readonly origX: number;
  readonly origY: number;
  readonly origW: number;
  readonly origH: number;
  moved: boolean;
}

interface VirtualBox {
  room: HTMLElement | null;
  layer: HTMLElement | null;
  col: Virtualizer<HTMLElement, HTMLElement> | null;
  row: Virtualizer<HTMLElement, HTMLElement> | null;
  emitX: ((offset: number, scrolling: boolean) => void) | null;
  emitY: ((offset: number, scrolling: boolean) => void) | null;
  emitRect: ((rect: { width: number; height: number }) => void) | null;
  /** Latest resolve-visible run: the virtualizer outlives any one render. */
  sync: (() => void) | null;
  grid: GridState;
  lastArtboards: readonly Artboard[] | null;
  lastSelected: string | null | undefined;
  lastPinned: ReadonlySet<string> | null;
  lastKey: string;
  lastZoom: number;
  size: { width: number; height: number };
  /** The room's client rect, read once per resize, never per wheel event. */
  rect: { left: number; top: number } | null;
  byId: Map<string, Artboard>;
  canvasActions: CanvasActions | null;
  ro: ResizeObserver | null;
}

/** Snap a dragged edge to other artboards' edges within 6 screen px. */
const snap = (value: number, edges: readonly number[], zoom: number): number => {
  let best = value;
  let gap = 6 / zoom;

  for (const edge of edges) {
    const distance = Math.abs(edge - value);

    if (distance <= gap) {
      gap = distance;
      best = edge;
    }
  }

  return best;
};

export const InfiniteCanvas = (props: CanvasProps) => {
  const { actions, pan } = props;

  const visible = atom<string[]>([]);
  const roomSize = atom({ height: 0, width: 0 });

  // A drag must survive the re-renders it causes, so it lives outside them.
  const session = atom.lazy<{ drag: Drag | null; room: HTMLElement | null }>(
    () => ({ drag: null, room: null }),
    { snapshot: false },
  );

  const box = atom.lazy<VirtualBox>(
    () => ({
      byId: new Map(),
      canvasActions: null,
      col: null,
      emitRect: null,
      emitX: null,
      emitY: null,
      grid: emptyGridState(),
      lastArtboards: null,
      lastKey: "",
      lastPinned: null,
      lastSelected: undefined,
      rect: null,
      sync: null,
      lastZoom: 0,
      layer: null,
      ro: null,
      room: null,
      row: null,
      size: { height: 0, width: 0 },
    }),
    { snapshot: false },
  );

  const space = atom(false);

  let gestures = box().canvasActions;

  if (!gestures) {
    gestures = {
      dragStart: (id, event) => {
        if (space()) {
          const position = untrack(() => pan());
          session().drag = {
            kind: "pan",
            moved: false,
            origH: 0,
            origW: 0,
            origX: 0,
            origY: 0,
            panX: position.x,
            panY: position.y,
            startX: event.clientX,
            startY: event.clientY,
          };

          return;
        }

        const found = box().byId.get(id);

        if (!found) {
          return;
        }

        event.stopPropagation();
        actions.select(id);
        actions.beginDrag();
        session().drag = {
          id,
          kind: "artboard",
          moved: false,
          origH: found.height,
          origW: found.width,
          origX: found.x,
          origY: found.y,
          panX: 0,
          panY: 0,
          startX: event.clientX,
          startY: event.clientY,
        };
        box().sync?.();
      },
      pick: (id, x, y) => {
        if (session().drag?.moved) {
          return;
        }

        if (box().lastSelected !== id) {
          actions.select(id);

          return;
        }

        actions.pick(id, x, y);
      },
      resizeStart: (id, corner, event) => {
        const found = box().byId.get(id);

        if (!found || untrack(() => props.viewOnly())) {
          return;
        }

        event.stopPropagation();
        actions.beginDrag();
        session().drag = {
          corner,
          id,
          kind: "resize",
          moved: false,
          origH: found.height,
          origW: found.width,
          origX: found.x,
          origY: found.y,
          panX: 0,
          panY: 0,
          startX: event.clientX,
          startY: event.clientY,
        };
        box().sync?.();
      },
    };

    box().canvasActions = gestures;
  }

  /** Move the one transformed layer; never re-renders. */
  const applyTransform = (): void => {
    const { layer } = box();

    if (!layer) {
      return;
    }

    const position = untrack(() => pan());
    const zoom = untrack(() => props.zoom());
    layer.style.transform = `translate3d(${String(position.x)}px, ${String(position.y)}px, 0) scale(${String(zoom)})`;
  };

  /** Layout offset of the viewport's top-left, in scaled world units. */
  const emitOffsets = (): void => {
    const state = box();
    const { originX, originY } = state.grid.grid;
    const zoom = untrack(() => props.zoom());
    const position = untrack(() => pan());
    state.emitX?.(-(position.x + originX * zoom), false);
    state.emitY?.(-(position.y + originY * zoom), false);
  };

  /** Recompute the visible set; re-renders only when it changes. */
  const syncVisible = (): void => {
    const state = box();

    let ids: string[];
    const colItems = state.col?.getVirtualItems() ?? [];
    const rowItems = state.row?.getVirtualItems() ?? [];

    if (props.flat || colItems.length === 0 || rowItems.length === 0) {
      ids = props.flat ? props.artboards.map((board) => board.id) : [];
    } else {
      let minCol = Infinity;
      let maxCol = -Infinity;
      let minRow = Infinity;
      let maxRow = -Infinity;

      for (const item of colItems) {
        minCol = Math.min(minCol, item.index);
        maxCol = Math.max(maxCol, item.index);
      }

      for (const item of rowItems) {
        minRow = Math.min(minRow, item.index);
        maxRow = Math.max(maxRow, item.index);
      }

      ids = idsInCells(state.grid.grid, minCol, maxCol, minRow, maxRow);
    }

    // Pinned artboards stay mounted even off-screen: unmounting an iframe
    // loses its state (selection, drag, resize, edit, playback).
    const keep = new Set(ids);
    const dragId = session().drag?.id;

    for (const id of [props.selected, dragId ?? null, ...props.pinned]) {
      if (id !== null && id !== undefined && !keep.has(id)) {
        keep.add(id);
      }
    }

    ids = [...keep].filter((id) => props.artboards.some((board) => board.id === id));

    const key = [...ids].toSorted().join(",");

    if (key !== state.lastKey) {
      state.lastKey = key;
      visible.set(ids);
      const zoom = untrack(() => props.zoom());
      const position = untrack(() => pan());
      actions.visible(ids, {
        height: state.size.height / zoom,
        width: state.size.width / zoom,
        x: -position.x / zoom,
        y: -position.y / zoom,
      });
    }
  };

  /** Grid follows artboard moves; counts follow the grid. Selection and pins
   * re-resolve the set (a pan already applied its offsets without the new
   * selection). Runs in render, where it only touches plain state; the
   * visible atom updates only when the set actually changes, so this
   * settles after one extra render. */
  const syncGrid = (): void => {
    const state = box();
    const gridChanged = state.lastArtboards !== props.artboards;

    const pinsChanged = state.lastSelected !== props.selected || state.lastPinned !== props.pinned;

    if (!gridChanged && !pinsChanged) {
      return;
    }

    state.lastArtboards = props.artboards;
    state.lastSelected = props.selected;
    state.lastPinned = props.pinned;

    if (gridChanged) {
      state.grid = updateGrid(state.grid, props.artboards);
      state.col?.setOptions({
        ...state.col.options,
        count: state.grid.grid.cols,
      });
      state.row?.setOptions({
        ...state.row.options,
        count: state.grid.grid.rows,
      });
      state.col?.measure();
      state.row?.measure();
      emitOffsets();
    }

    syncVisible();
  };

  const ensureVirtualizers = (): void => {
    const state = box();

    if (state.col || !state.room) {
      return;
    }

    // The virtualizer keeps this callback for its lifetime, across renders;
    // it must reach the current resolve-visible run, not the first one's.
    const onChange = (): void => {
      box().sync?.();
    };

    const common = {
      enabled: true,
      estimateSize: () => CELL * untrack(() => props.zoom()),
      // SAFETY: ensureVirtualizers returns early unless the room div is mounted, and the virtualizer only measures while it drives layout.
      getScrollElement: () => state.room as HTMLElement,
      initialRect: { height: state.size.height, width: state.size.width },
      onChange,
      overscan: 1,
      // The canvas pans by transform and never scrolls, and nothing
      // programmatic scrolls it: the observers are fed from the pan/zoom
      // atoms, so a write-back would only fight the pan (the mount writes
      // its zero over the initial pan and over fit's, and grid updates
      // rewrite it again on every arrival). This stays a no-op.
      scrollToFn: (): void => {
        // Nothing scrolls programmatically, so there is nothing to map back.
      },
    };

    state.col = new Virtualizer({
      ...common,
      count: state.grid.grid.cols,
      horizontal: true,
      // eslint-disable-next-line promise/prefer-await-to-callbacks -- virtual-core owns this subscribe/unsubscribe signature; there is no promise to await.
      observeElementOffset: (_instance, cb) => {
        state.emitX = cb;

        return () => {
          if (state.emitX === cb) {
            state.emitX = null;
          }
        };
      },
      // eslint-disable-next-line promise/prefer-await-to-callbacks -- virtual-core owns this subscribe/unsubscribe signature; there is no promise to await.
      observeElementRect: (_instance, cb) => {
        state.emitRect = cb;

        return () => {
          if (state.emitRect === cb) {
            state.emitRect = null;
          }
        };
      },
    });

    state.row = new Virtualizer({
      ...common,
      count: state.grid.grid.rows,
      // eslint-disable-next-line promise/prefer-await-to-callbacks -- virtual-core owns this subscribe/unsubscribe signature; there is no promise to await.
      observeElementOffset: (_instance, cb) => {
        state.emitY = cb;

        return () => {
          if (state.emitY === cb) {
            state.emitY = null;
          }
        };
      },
      // One rect observer drives both axes; the column one wins.
      // eslint-disable-next-line unicorn/no-useless-undefined -- virtual-core demands a void-or-cleanup return; the row deliberately observes nothing.
      observeElementRect: () => undefined,
    });

    state.col._willUpdate();
    state.row._willUpdate();
    state.col._didMount();
    state.row._didMount();
    emitOffsets();
    state.emitRect?.({ height: state.size.height, width: state.size.width });
    syncVisible();
  };

  /** Where the view stood on open, until the first fit: then null. */
  const opened = atom.lazy<{ value: { pan: { x: number; y: number }; zoom: number } | null }>(
    () => ({ value: untrack(() => ({ pan: pan(), zoom: props.zoom() })) }),
    { snapshot: false },
  );

  const toWorld = (clientX: number, clientY: number) => {
    const rect = box().rect ?? { left: 0, top: 0 };
    const position = untrack(() => pan());

    return {
      x: (clientX - rect.left - position.x) / props.zoom(),
      y: (clientY - rect.top - position.y) / props.zoom(),
    };
  };

  const zoomAt = (clientX: number, clientY: number, next: number): void => {
    const before = toWorld(clientX, clientY);
    actions.setZoom(clampZoom(next));
    const rect = box().rect ?? { left: 0, top: 0 };
    actions.setPan(
      clientX - rect.left - before.x * props.zoom(),
      clientY - rect.top - before.y * props.zoom(),
    );
  };

  // The first view keeps a 28 px margin left and above the content: a
  // fitted project that overflows the viewport left-aligns at that margin
  // instead of touching (or crossing) the edge.
  const FIRST_MARGIN = 28;

  const fit = (): void => {
    const { room } = session();

    // Live card state, not the scheduling render's props: the automatic
    // first fit is scheduled from one render and fires after later ones,
    // whose props this closure never sees. The room handle never changes
    // after mount, so only the boards need the live read.
    const boards = [...box().byId.values()];

    if (boards.length === 0 || !room) {
      return;
    }

    const rect = room.getBoundingClientRect();

    // A phone shows one whole artboard width, not the fitted project: the
    // selected board (landing on open) fills the width at a 28 px margin.
    if (untrack(() => props.viewOnly())) {
      const selected = box().lastSelected;
      const board = boards.find((entry) => entry.id === selected) ?? boards[0];

      if (!board) {
        return;
      }

      const zoom = Math.min(
        MAX_ZOOM,
        Math.max(0.001, (rect.width - FIRST_MARGIN * 2) / board.width),
      );

      const labelWorld = zoom >= LABEL_MIN_ZOOM ? LABEL_H / zoom : 0;
      actions.setZoom(zoom);
      actions.setPan(FIRST_MARGIN - board.x * zoom, FIRST_MARGIN - (board.y - labelWorld) * zoom);

      return;
    }

    let right = -Infinity;
    let bottom = -Infinity;
    let left = Infinity;
    let top = Infinity;

    for (const artboard of boards) {
      left = Math.min(left, artboard.x);
      top = Math.min(top, artboard.y);
      right = Math.max(right, artboard.x + artboard.width);
      bottom = Math.max(bottom, artboard.y + artboard.height);
    }

    // Fit ignores the interactive floor: a hundred artboards do not fit at
    // 10%, so the zoom goes as low as the content needs (never
    // degenerating on empty or single-point content). Labels ride above
    // the top row at a constant screen height, so they join the fitted
    // box: the first row opens fully visible including its names. Two
    // passes converge the label's world height, which itself depends on
    // the zoom being fitted.
    let zoom = MIN_ZOOM;

    for (let pass = 0; pass < 2; pass += 1) {
      const labelWorld = zoom >= LABEL_MIN_ZOOM ? LABEL_H / zoom : 0;

      const fitZoom = Math.min(
        (rect.width - 160) / (right - left),
        (rect.height - 160) / (bottom - top + labelWorld),
      );

      zoom = Number.isFinite(fitZoom) ? Math.min(MAX_ZOOM, Math.max(0.001, fitZoom)) : MIN_ZOOM;
    }

    const labelWorld = zoom >= LABEL_MIN_ZOOM ? LABEL_H / zoom : 0;
    const topWithLabels = top - labelWorld;

    actions.setZoom(zoom);
    actions.setPan(
      Math.max(
        80 + (rect.width - 160 - (right - left) * zoom) / 2 - left * zoom,
        FIRST_MARGIN - left * zoom,
      ),
      Math.max(
        80 + (rect.height - 160 - (bottom - topWithLabels) * zoom) / 2 - topWithLabels * zoom,
        FIRST_MARGIN - topWithLabels * zoom,
      ),
    );
  };

  watch.once(({ signal }) => {
    ensureVirtualizers();

    const ro = new ResizeObserver(() => {
      const { room } = box();

      if (!room) {
        return;
      }

      const rect = room.getBoundingClientRect();
      box().size = { height: rect.height, width: rect.width };
      box().rect = { left: rect.left, top: rect.top };
      roomSize.set({ height: rect.height, width: rect.width });
    });

    box().ro = ro;

    const watched = box().room;

    if (watched) {
      ro.observe(watched);
    }

    window.addEventListener(
      "keydown",
      (event: KeyboardEvent) => {
        // In the timeline, Space plays.
        const played =
          event.target instanceof Element && event.target.closest("[data-timeline]") !== null;

        if (event.key === " " && !played) {
          space.set(true);
        }
      },
      { signal },
    );
    window.addEventListener(
      "keyup",
      (event: KeyboardEvent) => {
        if (event.key === " ") {
          space.set(false);
        }
      },
      { signal },
    );

    signal.addEventListener("abort", () => {
      ro.disconnect();
      box().ro = null;
      box().col = null;
      box().row = null;
      box().emitX = null;
      box().emitY = null;
      box().emitRect = null;
    });
  });

  /**
   * Start fitted to the whole project, once the room is measured and its
   * first artboards are here: a live document arrives after mount. Whoever
   * already panned or zoomed keeps their view.
   */
  const fitFirst = (): void => {
    const first = opened().value;

    if (first === null || box().byId.size === 0 || roomSize().width === 0) {
      return;
    }

    opened().value = null;

    queueMicrotask(() => {
      if (untrack(() => pan()) === first.pan && untrack(() => props.zoom()) === first.zoom) {
        fit();
      }
    });
  };

  const reportViewport = (): void => {
    const zoom = untrack(() => props.zoom());
    const position = untrack(() => pan());
    const { height, width } = box().size;
    actions.viewport({
      height: height / zoom,
      width: width / zoom,
      x: -position.x / zoom,
      y: -position.y / zoom,
    });
  };

  // Pan moves the layer and the virtualizer offsets, never the list.
  watch(pan, () => {
    ensureVirtualizers();
    applyTransform();
    emitOffsets();
    reportViewport();
  });

  // Zoom rescales the layer and the cell estimates, then re-ranges.
  watch(props.zoom, () => {
    ensureVirtualizers();
    applyTransform();
    const zoom = props.zoom();
    const state = box();

    if (zoom !== state.lastZoom) {
      state.lastZoom = zoom;
      state.col?.measure();
      state.row?.measure();
    }

    emitOffsets();
    reportViewport();
  });

  // Room resizes re-range; the rect observer reads the measured size.
  watch(roomSize, () => {
    const size = roomSize();
    box().size = size;
    box().emitRect?.({ height: size.height, width: size.width });
    reportViewport();
  });

  const stop = (): void => {
    const { drag } = session();

    if (drag?.kind === "artboard" && drag.id && drag.moved) {
      const board = box().byId.get(drag.id);

      if (board) {
        const zoom = props.zoom();
        const others = props.artboards.filter((entry) => entry.id !== drag.id);
        const xs = others.flatMap((entry) => [entry.x, entry.x + entry.width]);
        const ys = others.flatMap((entry) => [entry.y, entry.y + entry.height]);
        actions.move(drag.id, snap(board.x, xs, zoom), snap(board.y, ys, zoom));
      }
    }

    actions.endDrag();
    session().drag = null;
    syncVisible();
  };

  const move = (event: PointerEvent): void => {
    const { drag } = session();

    if (!drag || !session().room) {
      return;
    }

    const dx = (event.clientX - drag.startX) / props.zoom();
    const dy = (event.clientY - drag.startY) / props.zoom();

    if (Math.abs(event.clientX - drag.startX) + Math.abs(event.clientY - drag.startY) > 4) {
      drag.moved = true;
    }

    if (drag.kind === "pan") {
      actions.setPan(
        drag.panX + (event.clientX - drag.startX),
        drag.panY + (event.clientY - drag.startY),
      );
    } else if (drag.kind === "artboard" && drag.id) {
      actions.move(drag.id, Math.round(drag.origX + dx), Math.round(drag.origY + dy));
    } else if (drag.kind === "resize" && drag.id && drag.corner) {
      const signX = drag.corner.includes("w") ? -1 : 1;
      const signY = drag.corner.includes("n") ? -1 : 1;
      const width = Math.max(200, Math.round(drag.origW + signX * dx));
      const height = Math.max(200, Math.round(drag.origH + signY * dy));

      if (drag.corner.includes("w") || drag.corner.includes("n")) {
        actions.move(
          drag.id,
          Math.round(drag.origX + (drag.corner.includes("w") ? drag.origW - width : 0)),
          Math.round(drag.origY + (drag.corner.includes("n") ? drag.origH - height : 0)),
        );
      }

      actions.resize(drag.id, width, height);
    }
  };

  const { zoom } = props;

  box().sync = syncVisible;
  box().byId = new Map(props.artboards.map((board) => [board.id, board]));
  props.cards.canvasRenders += 1;
  syncGrid();
  ensureVirtualizers();
  fitFirst();

  return (
    <div
      {...stylex.attrs(styles.root)}
      data-canvas=""
      ref={(element: HTMLElement | null) => {
        session().room = element;
        box().room = element;
        box().layer = null;

        if (element) {
          const rect = element.getBoundingClientRect();
          box().size = { height: rect.height, width: rect.width };
          box().rect = { left: rect.left, top: rect.top };
          roomSize.set({ height: rect.height, width: rect.width });
          const { ro } = box();

          if (ro) {
            ro.disconnect();
            ro.observe(element);
          }
        }
      }}
      onpointerdown={(event: PointerEvent) => {
        if (event.target instanceof HTMLElement && event.target.closest("[data-artboard]")) {
          return;
        }

        if (space() || event.button === 1) {
          const position = untrack(() => pan());
          session().drag = {
            kind: "pan",
            moved: false,
            origH: 0,
            origW: 0,
            origX: 0,
            origY: 0,
            panX: position.x,
            panY: position.y,
            startX: event.clientX,
            startY: event.clientY,
          };
          // SAFETY: the handler is bound on the canvas root div, so the event's current target is that div.
          (event.currentTarget as HTMLElement).setPointerCapture(event.pointerId);
        } else if (
          event.target instanceof HTMLElement &&
          event.target.dataset.canvas !== undefined
        ) {
          actions.select(null);
        }
      }}
      onpointermove={(event: PointerEvent) => move(event)}
      onpointerup={() => stop()}
      onwheel={(event: WheelEvent) => {
        event.preventDefault();

        if (event.ctrlKey || event.metaKey) {
          zoomAt(event.clientX, event.clientY, zoom() * Math.exp(-event.deltaY / 200));
        } else {
          // Shift turns a mouse wheel sideways. Some systems have already
          // swapped the axes by the time the event arrives, others have not.
          const sideways = event.shiftKey && event.deltaX === 0;
          const factor = event.deltaMode === 1 ? 16 : 1;
          const dx = sideways ? event.deltaY : event.deltaX;
          const dy = sideways ? 0 : event.deltaY;
          const position = untrack(() => pan());
          actions.setPan(position.x - dx * factor, position.y - dy * factor);
        }
      }}
    >
      <div {...stylex.attrs(styles.toolbar)}>
        <button
          aria-label="Zoom in"
          class={zoomIconButton}
          onclick={() => actions.setZoom(clampZoom(zoom() * 1.25))}
          type="button"
        >
          <Icon icon={Plus} />
        </button>
        <button
          aria-label="Zoom out"
          class={zoomIconButton}
          onclick={() => actions.setZoom(clampZoom(zoom() / 1.25))}
          type="button"
        >
          <Icon icon={Minus} />
        </button>
        <button title="Zoom to fit" class={zoomWideButton} onclick={fit} type="button">
          Fit · {Math.round(zoom() * 100)}%
        </button>
      </div>
      {props.artboards.length === 0 ? (
        <p {...stylex.attrs(styles.empty)}>Loading the fixture…</p>
      ) : (
        <div {...stylex.attrs(styles.viewport)}>
          <div
            {...stylex.attrs(styles.layer)}
            ref={(element: HTMLElement | null) => {
              box().layer = element;
              applyTransform();
            }}
          >
            {visible()
              .map((id) => box().byId.get(id))
              .filter((board): board is Artboard => board !== undefined)
              .map((board) => (
                <ArtboardCard
                  key={board.id}
                  actions={actions}
                  canvasActions={gestures}
                  id={board.id}
                  project={props.project}
                  viewOnly={props.viewOnly}
                  zoom={zoom}
                />
              ))}
          </div>
        </div>
      )}
    </div>
  );
};
