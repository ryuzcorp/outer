/** One line of the layers tree. */

import * as stylex from "@stylexjs/stylex";
import type { Layer } from "areia/source";
import type { Artboard } from "areia/stage";
import { input } from "coatx/input";
import { colors } from "coatx/tokens.stylex";
import {
  AppWindow,
  ChevronDown,
  ChevronRight,
  Clapperboard,
  Component,
  Heading,
  Image,
  Link,
  Lock,
  Minus,
  RectangleHorizontal,
  Repeat,
  Square,
  Type,
} from "lucide";
import type { IconNode } from "lucide";

import { ariaFlag } from "../aria.ts";
import { Icon } from "../icon.tsx";
import { kindName } from "./names.ts";
import type { Row } from "./rows.ts";

export const ROW_HEIGHT = 28;
export const INDENT = 12;

const styles = stylex.create({
  chevron: {
    alignItems: "center",
    color: colors.mutedForeground,
    display: "flex",
    flexShrink: 0,
    height: ROW_HEIGHT,
    justifyContent: "center",
    width: 16,
  },
  icon: { color: colors.mutedForeground, display: "flex", flexShrink: 0 },
  iconSelected: { color: "inherit" },
  inside: {
    boxShadow: `inset 0 0 0 2px ${colors.ring}`,
  },
  name: {
    flexGrow: 1,
    minWidth: 0,
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
  },
  rename: { flexGrow: 1, minWidth: 0 },
  row: {
    alignItems: "center",
    borderRadius: 6,
    boxSizing: "border-box",
    cursor: "default",
    display: "flex",
    gap: 6,
    height: ROW_HEIGHT,
    left: 4,
    outlineColor: colors.ring,
    outlineOffset: -2,
    outlineStyle: { default: "none", ":focus-visible": "solid" },
    outlineWidth: 2,
    paddingRight: 8,
    position: "absolute",
    right: 4,
    userSelect: "none",
  },
  rowHover: { backgroundColor: { default: null, ":hover": colors.accent } },
  rowSelected: { backgroundColor: colors.accent, color: colors.accentForeground, fontWeight: 600 },
});

const HEADING = /^h[1-6]$/u;

const TAG_ICONS = new Map<string, IconNode>([
  ["a", Link],
  ["button", RectangleHorizontal],
  ["hr", Minus],
  ["img", Image],
  ["p", Type],
  ["span", Type],
]);

const layerIcon = (layer: Layer): IconNode => {
  if (layer.component) {
    return Component;
  }

  return HEADING.test(layer.tag) ? Heading : (TAG_ICONS.get(layer.tag) ?? Square);
};

const boardIcon = (board: Artboard): IconNode => {
  if (board.duration !== undefined) {
    return Clapperboard;
  }

  return board.path === undefined ? Image : AppWindow;
};

export interface RowActions {
  readonly choose: (row: Row) => void;
  readonly focus: (row: Row) => void;
  readonly hover: (row: Row) => void;
  readonly key: (event: KeyboardEvent, index: number) => void;
  readonly press: (event: PointerEvent, row: Row) => void;
  readonly toggle: (row: Row) => void;
  readonly renameStart: (row: Row) => void;
  readonly renameEnd: (row: Row, name: string | null) => void;
  readonly mounted: (row: Row, element: HTMLElement) => void;
}

export interface RowViewProps {
  readonly row: Row;
  /** The source of the open artboard, to name its elements by kind. */
  readonly code: string;
  readonly index: number;
  readonly top: number;
  readonly selected: boolean;
  /** The row the tab key lands on. */
  readonly tabbable: boolean;
  readonly renaming: boolean;
  /** A drag would put the element inside this one. */
  readonly inside: boolean;
  readonly actions: RowActions;
}

/** An element's own words, else what kind of thing it is. */
const titleOf = (row: Row, code: string): string => {
  if (row.kind === "artboard") {
    return row.board.name;
  }

  const { layer } = row;

  return layer.label === layer.tag ? kindName(layer, code) : layer.label;
};

const Name = ({ row, code, renaming, actions }: RowViewProps) => {
  const label = titleOf(row, code);

  if (!renaming) {
    return (
      <span {...stylex.attrs(styles.name)} title={label}>
        {label}
      </span>
    );
  }

  return (
    <input
      {...stylex.attrs(styles.rename)}
      aria-label="Artboard name"
      class={input({ size: "sm" })}
      onblur={(event: FocusEvent) =>
        // SAFETY: the blur target is the input this handler is bound to.
        actions.renameEnd(row, (event.target as HTMLInputElement).value)
      }
      onclick={(event: MouseEvent) => event.stopPropagation()}
      onkeydown={(event: KeyboardEvent) => {
        event.stopPropagation();

        if (event.key === "Enter") {
          // SAFETY: the keydown target is the input this handler is bound to.
          actions.renameEnd(row, (event.target as HTMLInputElement).value);
        } else if (event.key === "Escape") {
          actions.renameEnd(row, null);
        }
      }}
      onpointerdown={(event: PointerEvent) => event.stopPropagation()}
      ref={(element: HTMLInputElement | null) => {
        if (element && element.dataset["ready"] === undefined) {
          element.dataset["ready"] = "";
          element.value = label;
          queueMicrotask(() => {
            element.focus();
            element.select();
          });
        }
      }}
    />
  );
};

export const RowView = (props: RowViewProps) => {
  const { row, actions, selected } = props;
  const layer = row.kind === "layer" ? row.layer : null;

  return (
    <div
      {...stylex.attrs(
        styles.row,
        selected ? styles.rowSelected : styles.rowHover,
        props.inside && styles.inside,
      )}
      aria-expanded={row.expanded === null ? undefined : ariaFlag(row.expanded)}
      aria-level={row.level}
      aria-posinset={row.position}
      aria-selected={ariaFlag(selected)}
      aria-setsize={row.setSize}
      data-row={row.kind === "artboard" ? row.board.id : row.layer.tag}
      onclick={() => actions.choose(row)}
      ondblclick={() => actions.renameStart(row)}
      onfocus={() => actions.focus(row)}
      onkeydown={(event: KeyboardEvent) => actions.key(event, props.index)}
      onpointerdown={(event: PointerEvent) => actions.press(event, row)}
      onpointerenter={() => actions.hover(row)}
      ref={(element: HTMLElement | null) => {
        if (element) {
          actions.mounted(row, element);
        }
      }}
      role="treeitem"
      style={{
        paddingLeft: `${String(4 + (row.level - 1) * INDENT)}px`,
        top: `${String(props.top)}px`,
      }}
      tabindex={props.tabbable ? 0 : -1}
    >
      <span
        {...stylex.attrs(styles.chevron)}
        aria-hidden="true"
        onclick={(event: MouseEvent) => {
          if (row.expanded !== null) {
            event.stopPropagation();
            actions.toggle(row);
          }
        }}
      >
        {row.expanded === null ? null : <Icon icon={row.expanded ? ChevronDown : ChevronRight} />}
      </span>
      <span {...stylex.attrs(styles.icon, selected && styles.iconSelected)}>
        <Icon icon={row.kind === "artboard" ? boardIcon(row.board) : layerIcon(row.layer)} />
      </span>
      <Name {...props} />
      {layer?.repeated === true ? (
        <span {...stylex.attrs(styles.icon)} aria-label="Repeated" title="Repeated by the code">
          <Icon icon={Repeat} />
        </span>
      ) : null}
      {layer?.locked === undefined ? null : (
        <span {...stylex.attrs(styles.icon)} aria-label="Locked" title={layer.locked}>
          <Icon icon={Lock} />
        </span>
      )}
    </div>
  );
};
