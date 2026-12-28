/**
 * The layers list: every artboard, and under the selected one its element
 * tree. A real tree for the keyboard and for screen readers, virtualized so
 * a thousand artboards cost what a screenful does. It only reports what the
 * person asked for; the studio changes the document.
 */

import * as stylex from "@stylexjs/stylex";
import {
  Virtualizer,
  defaultRangeExtractor,
  elementScroll,
  observeElementOffset,
  observeElementRect,
} from "@tanstack/virtual-core";
import type { Range } from "@tanstack/virtual-core";
import type { Layer, Place } from "areia/source";
import type { Artboard } from "areia/stage";
import { button } from "coatx/button";
import { colors } from "coatx/tokens.stylex";
import { atom, untrack, watch } from "ilha";
import { PanelLeftClose } from "lucide";

import { Icon } from "../icon.tsx";
import { startRowDrag } from "./drag.ts";
import type { Drop, RowDragging } from "./drag.ts";
import { treeKey } from "./keys.ts";
import type { TreeKey } from "./keys.ts";
import { INDENT, ROW_HEIGHT, RowView } from "./row-view.tsx";
import type { RowActions } from "./row-view.tsx";
import { buildRows } from "./rows.ts";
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
  /** Who held the keys at the last render, while the page still showed it. */
  focusNode: HTMLElement | null;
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

/**
 * The row the Tab key lands on, among the rendered ones: the wanted row
 * when it is on screen, else the first row on screen. There is always
 * exactly one.
 */
const tabbableRow = (
  rows: readonly Row[],
  rendered: readonly number[],
  wanted: string | null,
): string | null => {
  if (wanted !== null && rendered.some((index) => rows[index]?.key === wanted)) {
    return wanted;
  }

  return rendered.map((index) => rows[index]?.key).find((key) => key !== undefined) ?? null;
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

/** How often a lost focus waits for its row to render before giving up. */
const SETTLE_TRIES = 20;

/**
 * Focus the active row's node once it is in the page. The node carries its
 * row's key, so a commit that has not landed yet cannot pass off another
 * row for it: without a match this tries again.
 */
const settleRow = (box: Box, selected: string | null, tries: number): void => {
  const { active, tree } = box;

  if (!tree || document.activeElement instanceof HTMLInputElement) {
    return;
  }

  const index = activeIndex(box.rows, active, selected);

  if (index === -1) {
    return;
  }

  const key = box.rows[index]?.key;
  const wanted = tree.querySelector<HTMLElement>(`[data-index="${String(index)}"]`);

  if (wanted && wanted.dataset.key === key) {
    if (document.activeElement !== wanted) {
      wanted.focus({ preventScroll: true });
    }
  } else if (tries > 0) {
    queueMicrotask(() => settleRow(box, selected, tries - 1));
  }
};

/**
 * Put the focus back where the keys were. An edit can remount the focused
 * row, which drops the focus to the page, or reuse its node for another
 * element; the render remembered who held the keys while their row still
 * stood for their element.
 */
const settle = (box: Box, selected: string | null): void => {
  // The keys were elsewhere at the last render: nothing here may take them.
  if (box.focusNode === null) {
    return;
  }

  box.focusNode = null;

  const { active, tree } = box;

  if (!tree || document.activeElement instanceof HTMLInputElement) {
    return;
  }

  const focus = document.activeElement;

  // Deliberately elsewhere: the canvas, the inspector, a button.
  if (focus !== document.body && !tree.contains(focus)) {
    return;
  }

  const index = activeIndex(box.rows, active, selected);
  const want = index === -1 ? null : (box.rows[index]?.key ?? null);

  // Still on the element's own row.
  if (want !== null && focus instanceof HTMLElement && focus.dataset.key === want) {
    return;
  }

  if (want === null) {
    // The element is gone: the tree takes the keys, with no row to hit.
    tree.focus({ preventScroll: true });

    return;
  }

  // On a row that now stands for another element, or on the bare page.
  settleRow(box, selected, SETTLE_TRIES);
};

/**
 * Follow a render with what only a render can see: who holds the keys while
 * the page still shows them, so a settle can put the focus back when their
 * row is gone or stands for another element; scroll a new selection into
 * view; refresh a drag when someone else changed the rows.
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

  const focus = document.activeElement;
  state.focusNode =
    focus instanceof HTMLElement && state.tree?.contains(focus) === true ? focus : null;
  queueMicrotask(() => settle(state, props.selected));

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

  const box = atom.lazy<Box>(
    () => ({
      active: null,
      built: "",
      drag: null,
      focusNode: null,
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
    // The active row stays rendered, so scrolling never takes its focus.
    rangeExtractor: (range: Range) => {
      const shown = defaultRangeExtractor(range);
      const at = activeIndex(box().rows, box().active, now().selected);

      return at === -1 || shown.includes(at) ? shown : [...shown, at].toSorted((a, b) => a - b);
    },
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

  const focusRow = (index: number): void => {
    const row = box().rows[index];

    if (row) {
      activate(row);
      box().virtual?.scrollToIndex(index, { align: "auto" });
      settleRow(box(), props.selected, SETTLE_TRIES);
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
  };

  const choose = (row: Row): void => {
    activate(row);

    if (row.kind === "artboard") {
      now().onSelect(row.board.id);
    } else {
      now().onPick(row.layer.start);
    }
  };

  const run = (action: TreeKey, row: Row): void => {
    switch (action.do) {
      case "focus": {
        focusRow(action.index);
        break;
      }

      case "open":
      case "close": {
        activate(row);
        setOpen(row, action.do === "open");
        break;
      }

      case "choose": {
        choose(row);
        break;
      }

      case "rename": {
        renaming.set(row.key);
        break;
      }

      case "step": {
        step(row, action.by);
        break;
      }

      default: {
        if (row.kind === "artboard") {
          now().onRemoveArtboard(row.board.id);
        } else {
          now().onRemove(row.layer.start);
        }

        break;
      }
    }
  };

  /** The tree has the focus but no row does: arrows go to one. */
  const treeKeys = (event: KeyboardEvent, tabbable: number): void => {
    if (event.target !== event.currentTarget || event.ctrlKey || event.metaKey || event.altKey) {
      return;
    }

    if (event.key === "Delete" || event.key === "Backspace") {
      if (!event.repeat) {
        now().onNothing();
      }
    } else if (["ArrowDown", "ArrowUp", "End", "Home"].includes(event.key)) {
      focusRow(tabbable);
    } else {
      return;
    }

    event.preventDefault();
    event.stopPropagation();
  };

  const actions: RowActions = {
    choose,
    focus: activate,
    hover: (row) => now().onHover(row.kind === "layer" ? row.layer.start : null),
    key: (event, index) => {
      const row = box().rows[index];
      const action = row && treeKey(event, row, index, box().rows.length);

      if (!row || !action) {
        return;
      }

      // A held key must not go on deleting sibling after sibling.
      if (action.do === "remove" && event.repeat) {
        event.preventDefault();

        return;
      }

      event.preventDefault();
      event.stopPropagation();
      run(action, row);
    },
    press: (event, row) => {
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

  // The Tab key lands on the active row, else the selection, else the first.
  const focusKey = rows[at]?.key ?? selectedKey ?? rows[0]?.key ?? null;
  const rendered = (virtual?.getVirtualItems() ?? []).map((item) => item.index);
  const tabbable = tabbableRow(rows, rendered, focusKey);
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
          aria-label="Artboards and elements"
          onkeydown={(event: KeyboardEvent) =>
            treeKeys(
              event,
              rows.findIndex((row) => row.key === tabbable),
            )
          }
          ref={(element: HTMLElement | null) => {
            if (element) {
              box().tree = element;
            }
          }}
          role="tree"
          tabindex="-1"
          style={{ height: `${String(virtual?.getTotalSize() ?? 0)}px`, position: "relative" }}
        >
          {(virtual?.getVirtualItems() ?? []).map((item) => {
            const row = rows[item.index];

            return row ? (
              <RowView
                actions={actions}
                code={props.code}
                index={item.index}
                inside={dropping?.place === "inside" && dropping.index === item.index}
                key={row.key}
                renaming={renamed === row.key}
                row={row}
                selected={row.key === selectedKey}
                tabbable={row.key === tabbable}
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
