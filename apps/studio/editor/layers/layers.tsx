/**
 * The layers list: every artboard, and under the selected one its element
 * tree. A real tree for the keyboard and for screen readers, virtualized so
 * a thousand artboards cost what a screenful does. It only reports what the
 * person asked for; the studio changes the document.
 */

import * as stylex from "@stylexjs/stylex";
import {
  Virtualizer,
  elementScroll,
  observeElementOffset,
  observeElementRect,
} from "@tanstack/virtual-core";
import type { Layer, Place } from "areia/source";
import type { Artboard } from "areia/stage";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { atom, untrack, watch } from "ilha";
import { PanelLeftClose } from "lucide";

import { Icon } from "../icon.tsx";
import { startRowDrag } from "./drag.ts";
import type { Drop, RowDragging } from "./drag.ts";
import { INDENT, ROW_HEIGHT, RowView } from "./row-view.tsx";
import type { RowActions } from "./row-view.tsx";
import { buildRows, rowId } from "./rows.ts";
import type { Row } from "./rows.ts";

const styles = stylex.create({
  head: {
    alignItems: "center",
    display: "flex",
    flexShrink: 0,
    justifyContent: "space-between",
    paddingBlock: 6,
    paddingLeft: 12,
    paddingRight: 6,
  },
  line: {
    backgroundColor: colors.ring,
    height: 2,
    pointerEvents: "none",
    position: "absolute",
    right: 4,
    zIndex: 2,
  },
  root: {
    backgroundColor: colors.card,
    borderRightColor: colors.border,
    borderRightStyle: "solid",
    borderRightWidth: 1,
    display: "flex",
    flexDirection: "column",
    flexShrink: 0,
    fontSize: 13,
    minHeight: 0,
    width: 240,
  },
  scroll: { flexGrow: 1, minHeight: 0, overflowY: "auto", position: "relative" },
  tree: {
    outlineColor: colors.ring,
    outlineOffset: -2,
    outlineStyle: { default: "none", ":focus-visible": "solid" },
    outlineWidth: 2,
  },
  title: { fontSize: 13, fontWeight: 700, margin: 0 },
});

const iconSmall = button({ size: "iconSm", variant: "ghost" });

export interface LayersProps {
  readonly artboards: readonly Artboard[];
  readonly selected: string | null;
  /** The selected artboard's element tree. */
  readonly layers: readonly Layer[];
  /** The source `layers` was read from. */
  readonly code: string;
  /** Where the selected element starts in that artboard's file. */
  readonly element: number | null;
  readonly onSelect: (id: string) => void;
  readonly onPick: (start: number) => void;
  readonly onHover: (start: number | null) => void;
  readonly onRename: (id: string, name: string) => void;
  readonly onRemoveArtboard: (id: string) => void;
  readonly onRemove: (start: number) => void;
  /** Delete was pressed with no row for it to act on. */
  readonly onNothing: () => void;
  /** Where the moved element starts now; null when it did not move. */
  readonly onMove: (start: number, target: number, place: Place) => number | null;
  /** Follow the element at `start` through everyone's edits. */
  readonly onHold: (start: number) => () => number | null;
  readonly onClose: () => void;
}

/**
 * The row the keys act on: an artboard's by its key, an element's followed
 * wherever edits move it, never by its place in the list.
 */
type Active =
  | { readonly key: string }
  | { readonly board: string | null; readonly held: () => number | null };

interface Box {
  scroll: HTMLElement | null;
  virtual: Virtualizer<HTMLElement, HTMLElement> | null;
  /** Stops the virtualizer observing the list. */
  release: (() => void) | null;
  rows: readonly Row[];
  active: Active | null;
  tree: HTMLElement | null;
  /** The last selection scrolled into view. */
  shown: string | null;
  props: LayersProps | null;
  drag: RowDragging | null;
  /** What the rows of the last render were built from. */
  built: string;
}

const selectedRow = (rows: readonly Row[], props: LayersProps): string | null => {
  const element =
    props.element === null
      ? undefined
      : rows.find((row) => row.kind === "layer" && row.layer.start === props.element);

  return element?.key ?? (props.selected === null ? null : `a:${props.selected}`);
};

/** The arrows that move the active row to another one. */
const isArrow = (key: string): boolean =>
  key === "ArrowDown" || key === "ArrowUp" || key === "End" || key === "Home";

/** Alt+Up and Alt+Down step the active element past its sibling. */
const altStep = (
  event: KeyboardEvent,
  row: Row | null,
  step: (row: Row, by: -1 | 1) => void,
): void => {
  const { key } = event;

  if ((key === "ArrowUp" || key === "ArrowDown") && row?.kind === "layer") {
    event.preventDefault();
    event.stopPropagation();
    step(row, key === "ArrowUp" ? -1 : 1);
  }
};

/** Where an arrow moves the active row: a neighbor, an end, or the selection. */
const arrowTo = (
  rows: readonly Row[],
  at: number,
  selectedKey: string | null,
  key: string,
): number => {
  const base =
    at === -1
      ? Math.max(
          0,
          rows.findIndex((entry) => entry.key === selectedKey),
        )
      : at;

  if (key === "ArrowDown") {
    return Math.min(rows.length - 1, base + 1);
  }

  if (key === "ArrowUp") {
    return Math.max(0, base - 1);
  }

  if (key === "End") {
    return rows.length - 1;
  }

  return 0;
};

/** Open or close the active branch, or move onto the branch beside it. */
const branchActive = (
  row: Row,
  at: number,
  forward: boolean,
  setOpen: (row: Row, open: boolean) => void,
  show: (index: number) => void,
): void => {
  if (forward) {
    if (row.expanded === false) {
      setOpen(row, true);
    } else if (row.expanded === true) {
      show(at + 1);
    }

    return;
  }

  if (row.expanded === true) {
    setOpen(row, false);
  } else if (row.parent !== -1) {
    show(row.parent);
  }
};

/** Delete the active row's element, or refuse when no row is active. */
const removeActiveRow = (now: () => LayersProps, rows: readonly Row[], at: number): void => {
  const row = rows[at] ?? null;

  if (!row) {
    now().onNothing();
  } else if (row.kind === "artboard") {
    now().onRemoveArtboard(row.board.id);
  } else {
    now().onRemove(row.layer.start);
  }
};

/** Where the active row is now; -1 once it is gone. */
const activeIndex = (
  rows: readonly Row[],
  active: Active | null,
  selected: string | null,
): number => {
  if (active === null) {
    return -1;
  }

  if ("key" in active) {
    return rows.findIndex((row) => row.key === active.key);
  }

  const start = active.board === selected ? active.held() : null;

  return start === null
    ? -1
    : rows.findIndex((row) => row.kind === "layer" && row.layer.start === start);
};

/**
 * Follow a render with what only the render knows: refresh a drag when
 * someone else changed the rows, and scroll a new selection into view.
 * DOM focus stays on the tree itself throughout.
 */
const syncTree = (
  state: Box,
  props: LayersProps,
  virtual: Virtualizer<HTMLElement, HTMLElement> | null,
  rows: readonly Row[],
  selectedKey: string | null,
): void => {
  const built = `${String(props.artboards.length)}\n${props.code}`;

  // A drop line must follow the rows when someone else changes them.
  if (state.built !== built) {
    state.built = built;
    queueMicrotask(() => state.drag?.refresh());
  }

  if (selectedKey === state.shown || !virtual) {
    return;
  }

  state.shown = selectedKey;
  const found = rows.findIndex((row) => row.key === selectedKey);

  if (found !== -1) {
    queueMicrotask(() => virtual.scrollToIndex(found, { align: "auto" }));
  }
};

export const Layers = (props: LayersProps) => {
  const tick = atom(0);
  const closed = atom<ReadonlySet<string>>(new Set());
  const renaming = atom<string | null>(null);
  const drop = atom<Drop | null>(null);
  /** The tree keeps DOM focus; the ring follows the keyboard onto the active row. */
  const visible = atom(false);

  const box = atom.lazy<Box>(
    () => ({
      active: null,
      built: "",
      drag: null,
      props: null,
      release: null,
      rows: [],
      scroll: null,
      shown: null,
      tree: null,
      virtual: null,
    }),
    { snapshot: false },
  );

  const rows = buildRows(props.artboards, props.selected, props.layers, closed());
  box().rows = rows;
  box().props = props;

  /** Handlers outlive a render: they read the newest props. */
  const now = (): LayersProps => box().props ?? props;

  const rerender = (): void => {
    tick.set(untrack(() => tick()) + 1);
  };

  const options = () => ({
    count: box().rows.length,
    estimateSize: () => ROW_HEIGHT,
    getItemKey: (index: number) => box().rows[index]?.key ?? index,
    getScrollElement: () => box().scroll,
    observeElementOffset,
    observeElementRect,
    onChange: rerender,
    overscan: 8,
    scrollToFn: elementScroll,
  });

  const mount = (element: HTMLElement | null): void => {
    const state = box();

    // A render passes null and then the same list again: not a new one.
    if (element === null || element === state.scroll) {
      return;
    }

    state.scroll = element;
    state.virtual = new Virtualizer<HTMLElement, HTMLElement>(options());
    state.release = state.virtual._didMount();
    state.virtual._willUpdate();
    queueMicrotask(rerender);
  };

  watch.once(({ signal }) => {
    signal.addEventListener("abort", () => {
      box().release?.();
      box().virtual = null;
    });
  });

  const { virtual } = box();
  virtual?.setOptions(options());
  virtual?._willUpdate();
  // Re-render when the visible range moves.
  tick();

  const selectedKey = selectedRow(rows, props);
  const at = activeIndex(rows, box().active, props.selected);

  if (at === -1) {
    box().active = null;
  }

  syncTree(box(), props, virtual, rows, selectedKey);

  const setOpen = (row: Row, open: boolean): void => {
    // Opening another artboard is selecting it: only that one shows a tree.
    if (row.kind === "artboard" && row.board.id !== now().selected) {
      now().onSelect(row.board.id);
    }

    const next = new Set(closed());

    if (open) {
      next.delete(row.key);
    } else {
      next.add(row.key);
    }

    closed.set(next);
  };

  const follow = (start: number): void => {
    box().active = { board: now().selected, held: now().onHold(start) };
    rerender();
  };

  const activate = (row: Row): void => {
    if (box().rows[activeIndex(box().rows, box().active, now().selected)]?.key === row.key) {
      return;
    }

    if (row.kind === "layer") {
      follow(row.layer.start);
    } else {
      box().active = { key: row.key };
      rerender();
    }
  };

  /** Make a row active and bring it into view. */
  const show = (index: number): void => {
    const row = box().rows[index];

    if (row) {
      activate(row);
      box().virtual?.scrollToIndex(index, { align: "auto" });
    }
  };

  /** Move an element, and keep the keys on it if they were. */
  const move = (start: number, target: number, place: Place): void => {
    const slot = activeIndex(box().rows, box().active, now().selected);
    const active = box().rows[slot];
    const held = active?.kind === "layer" && active.layer.start === start;
    const moved = now().onMove(start, target, place);

    if (held && moved !== null) {
      follow(moved);
    }
  };

  /** Alt+Up and Alt+Down step an element past its sibling, keeping focus. */
  const step = (row: Row, by: -1 | 1): void => {
    if (row.kind !== "layer") {
      return;
    }

    const target = box().rows.find(
      (entry) => entry.parent === row.parent && entry.position === row.position + by,
    );

    if (target?.kind !== "layer") {
      return;
    }

    move(row.layer.start, target.layer.start, by === -1 ? "before" : "after");

    const activeAt = activeIndex(box().rows, box().active, now().selected);

    if (activeAt !== -1) {
      box().virtual?.scrollToIndex(activeAt, { align: "auto" });
    }
  };

  /** A press makes the row active and keeps DOM focus on the tree. */
  const choose = (row: Row): void => {
    activate(row);
    box().tree?.focus({ preventScroll: true });

    if (row.kind === "artboard") {
      now().onSelect(row.board.id);
    } else {
      now().onPick(row.layer.start);
    }
  };

  /** The tree's keys act on the active row; arrows move it. */
  const onTreeKey = (event: KeyboardEvent): void => {
    // Typing a new artboard name belongs to the input.
    if (event.target instanceof HTMLInputElement) {
      return;
    }

    if (event.ctrlKey || event.metaKey) {
      return;
    }

    const activeAt = activeIndex(box().rows, box().active, now().selected);
    const row = box().rows[activeAt] ?? null;
    const { key } = event;

    if (event.altKey) {
      altStep(event, row, step);

      return;
    }

    if (isArrow(key)) {
      event.preventDefault();
      event.stopPropagation();
      show(arrowTo(box().rows, activeAt, selectedKey, key));

      return;
    }

    if (key === "ArrowRight" || key === "ArrowLeft") {
      if (row) {
        event.preventDefault();
        event.stopPropagation();
        branchActive(row, activeAt, key === "ArrowRight", setOpen, show);
      }

      return;
    }

    if (key === "Enter" || key === " ") {
      if (row) {
        event.preventDefault();
        event.stopPropagation();
        choose(row);
      }

      return;
    }

    if (key === "F2") {
      if (row?.kind === "artboard") {
        event.preventDefault();
        event.stopPropagation();
        renaming.set(row.key);
      }

      return;
    }

    if (key === "Delete" || key === "Backspace") {
      // A held key must not go on deleting sibling after sibling.
      event.preventDefault();
      event.stopPropagation();

      if (!event.repeat) {
        removeActiveRow(now, box().rows, activeAt);
      }
    }
  };

  const actions: RowActions = {
    choose,
    hover: (row) => now().onHover(row.kind === "layer" ? row.layer.start : null),
    press: (event, row) => {
      activate(row);
      box().tree?.focus({ preventScroll: true });

      const { scroll } = box();

      if (scroll && row.kind === "layer") {
        box().drag = startRowDrag(event, row, {
          code: () => now().code,
          done: (from, to) => move(from, to.target, to.place),
          held: now().onHold(row.layer.start),
          over: (to) => drop.set(to),
          rows: () => box().rows,
          scroll,
        });
      }
    },
    renameEnd: (row, name) => {
      if (untrack(() => renaming()) !== row.key || row.kind !== "artboard") {
        return;
      }

      renaming.set(null);
      box().tree?.focus({ preventScroll: true });

      if (name !== null && name.trim() !== "" && name.trim() !== row.board.name) {
        now().onRename(row.board.id, name.trim());
      }
    },
    renameStart: (row) => {
      if (row.kind === "artboard") {
        renaming.set(row.key);
      }
    },
    toggle: (row) => setOpen(row, row.expanded !== true),
  };

  // The one tab stop names the active row when it is on screen.
  const activeKey = at === -1 ? null : (rows[at]?.key ?? null);
  const rendered = (virtual?.getVirtualItems() ?? []).map((item) => item.index);

  const activeId =
    activeKey !== null && rendered.some((index) => rows[index]?.key === activeKey)
      ? rowId(activeKey)
      : undefined;

  const ring = visible();
  const dropping = drop();
  const renamed = renaming();

  return (
    <nav {...stylex.attrs(styles.root)} aria-label="Layers" data-layers="">
      <div {...stylex.attrs(styles.head)}>
        <h2 {...stylex.attrs(styles.title)}>Layers</h2>
        <button
          aria-label="Hide layers"
          class={iconSmall}
          onclick={props.onClose}
          title="Hide layers"
          type="button"
        >
          <Icon icon={PanelLeftClose} />
        </button>
      </div>
      <div {...stylex.attrs(styles.scroll)} onpointerleave={() => now().onHover(null)} ref={mount}>
        <div
          {...stylex.attrs(styles.tree)}
          aria-activedescendant={activeId}
          aria-label="Artboards and elements"
          onblur={() => visible.set(false)}
          onfocus={(event: FocusEvent) => {
            const tree = event.currentTarget;
            visible.set(tree instanceof HTMLElement && tree.matches(":focus-visible"));
          }}
          onkeydown={onTreeKey}
          ref={(element: HTMLElement | null) => {
            if (element) {
              box().tree = element;
            }
          }}
          role="tree"
          tabindex={0}
          style={{ height: `${String(virtual?.getTotalSize() ?? 0)}px`, position: "relative" }}
        >
          {(virtual?.getVirtualItems() ?? []).map((item) => {
            const row = rows[item.index];

            return row ? (
              <RowView
                actions={actions}
                code={props.code}
                inside={dropping?.place === "inside" && dropping.index === item.index}
                key={row.key}
                renaming={renamed === row.key}
                ring={ring && row.key === activeKey}
                row={row}
                selected={row.key === selectedKey}
                top={item.start}
              />
            ) : null;
          })}
          {dropping && dropping.place !== "inside" ? (
            <div
              {...stylex.attrs(styles.line)}
              data-drop-line=""
              style={{
                left: `${String(8 + ((rows[dropping.index]?.level ?? 1) - 1) * INDENT)}px`,
                top: `${String(
                  (dropping.index + (dropping.place === "after" ? 1 : 0)) * ROW_HEIGHT - 1,
                )}px`,
              }}
            />
          ) : null}
        </div>
      </div>
    </nav>
  );
};
