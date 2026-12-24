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
import { treeKey } from "./keys.ts";
import type { TreeKey } from "./keys.ts";
import { INDENT, ROW_HEIGHT, RowView } from "./row-view.tsx";
import type { RowActions } from "./row-view.tsx";
import { buildRows, layerKey } from "./rows.ts";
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
  readonly onMove: (start: number, target: number, place: Place) => void;
  /** Follow the element at `start` through everyone's edits. */
  readonly onHold: (start: number) => () => number | null;
  readonly onClose: () => void;
}

interface Box {
  scroll: HTMLElement | null;
  virtual: Virtualizer<HTMLElement, HTMLElement> | null;
  /** Stops the virtualizer observing the list. */
  release: (() => void) | null;
  rows: readonly Row[];
  /** A row to focus once it has rendered. */
  focus: string | null;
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

export const Layers = (props: LayersProps) => {
  const tick = atom(0);
  const closed = atom<ReadonlySet<string>>(new Set());
  const focused = atom<string | null>(null);
  const renaming = atom<string | null>(null);
  const drop = atom<Drop | null>(null);

  const box = atom.lazy<Box>(
    () => ({
      built: "",
      drag: null,
      focus: null,
      props: null,
      release: null,
      rows: [],
      scroll: null,
      shown: null,
      virtual: null,
    }),
    { snapshot: false },
  );

  const rows = buildRows(props.artboards, props.selected, props.layers, closed());
  box().rows = rows;
  box().props = props;

  // A drop line must follow the rows when someone else changes them.
  const built = `${String(props.artboards.length)}\n${props.code}`;

  if (box().built !== built) {
    box().built = built;
    queueMicrotask(() => box().drag?.refresh());
  }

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

  if (selectedKey !== box().shown && virtual) {
    box().shown = selectedKey;
    const at = rows.findIndex((row) => row.key === selectedKey);

    if (at !== -1) {
      queueMicrotask(() => virtual.scrollToIndex(at, { align: "auto" }));
    }
  }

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

  const focusRow = (index: number): void => {
    const row = box().rows[index];

    if (row) {
      box().focus = row.key;
      focused.set(row.key);
      box().virtual?.scrollToIndex(index, { align: "auto" });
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

    const path = row.key.slice(2).split(".").map(Number);
    path[path.length - 1] = row.position - 1 + by;
    box().focus = layerKey(path);
    focused.set(layerKey(path));
    now().onMove(row.layer.start, target.layer.start, by === -1 ? "before" : "after");
  };

  const choose = (row: Row): void => {
    box().focus = row.key;
    focused.set(row.key);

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
        box().focus = row.key;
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

  const actions: RowActions = {
    choose,
    focus: (row) => {
      if (focused() !== row.key) {
        focused.set(row.key);
      }
    },
    hover: (row) => now().onHover(row.kind === "layer" ? row.layer.start : null),
    key: (event, index) => {
      const row = box().rows[index];
      const action = row && treeKey(event, row, index, box().rows.length);

      if (row && action) {
        event.preventDefault();
        event.stopPropagation();
        run(action, row);
      }
    },
    mounted: (row, element) => {
      if (box().focus === row.key) {
        box().focus = null;
        queueMicrotask(() => element.focus({ preventScroll: true }));
      }
    },
    press: (event, row) => {
      const { scroll } = box();

      if (scroll && row.kind === "layer") {
        box().drag = startRowDrag(event, row, {
          code: () => now().code,
          done: (from, to) => now().onMove(from, to.target, to.place),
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
      box().focus = row.key;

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

  const focusKey = focused() ?? selectedKey ?? rows[0]?.key ?? null;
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
          aria-label="Artboards and elements"
          role="tree"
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
                tabbable={row.key === focusKey}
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
