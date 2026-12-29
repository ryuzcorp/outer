/** The canvas keyboard, and the list of it behind `?`. */

import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { kbd } from "coatx/kbd";
import { colors, shadows } from "coatx/tokens.stylex";

export const HELP_ID = "studio-shortcuts";

const styles = stylex.create({
  list: {
    columnGap: 16,
    display: "grid",
    gridTemplateColumns: "auto 1fr",
    margin: 0,
    rowGap: 6,
  },
  popover: {
    backgroundColor: colors.popover,
    borderColor: colors.border,
    borderRadius: 12,
    borderStyle: "solid",
    borderWidth: 1,
    boxShadow: shadows.lg,
    color: colors.popoverForeground,
    fontSize: 13,
    inset: "auto",
    margin: 0,
    padding: 16,
    position: "fixed",
    right: 12,
    top: 50,
  },
  term: { margin: 0 },
  title: { fontSize: 13, fontWeight: 700, margin: "0 0 10px" },
});

const SHORTCUTS = [
  ["Delete", "Remove the selection"],
  ["Ctrl D", "Duplicate"],
  ["Ctrl C / X / V", "Copy, cut, paste"],
  ["Enter", "Edit text"],
  ["Escape", "Select the parent, then the artboard"],
  ["Arrows", "Nudge a positioned element (Shift for 10)"],
  ["Alt Up / Down", "Reorder in layers"],
  ["Ctrl Z / Shift Ctrl Z", "Undo, redo"],
  ["Space and drag", "Pan"],
  ["?", "This list"],
] as const;

const help = button({ size: "iconSm", variant: "outline" });

export const ShortcutHelp = () => (
  <>
    <button
      aria-label="Keyboard shortcuts"
      class={help}
      // Set as an attribute: the typed JSX has no invoker props yet.
      ref={(element: HTMLButtonElement | null) => element?.setAttribute("popovertarget", HELP_ID)}
      title="Keyboard shortcuts"
      type="button"
    >
      ?
    </button>
    <div {...stylex.attrs(styles.popover)} id={HELP_ID} popover="auto" role="dialog">
      <h2 {...stylex.attrs(styles.title)}>Keyboard shortcuts</h2>
      <dl {...stylex.attrs(styles.list)}>
        {SHORTCUTS.map(([keys, what]) => (
          <>
            <dt key={keys} {...stylex.attrs(styles.term)}>
              <kbd class={kbd()}>{keys}</kbd>
            </dt>
            <dd key={`${keys}-what`} {...stylex.attrs(styles.term)}>
              {what}
            </dd>
          </>
        ))}
      </dl>
    </div>
  </>
);

export interface ShortcutActions {
  readonly undo: () => void;
  readonly redo: () => void;
  readonly remove: () => void;
  readonly duplicate: () => void;
  readonly copy: () => boolean;
  readonly cut: () => void;
  readonly paste: () => void;
  readonly up: () => boolean;
  readonly edit: () => void;
  readonly nudge: (dx: number, dy: number) => boolean;
}

const ARROWS: ReadonlyMap<string, readonly [number, number]> = new Map([
  ["ArrowUp", [0, -1]],
  ["ArrowDown", [0, 1]],
  ["ArrowLeft", [-1, 0]],
  ["ArrowRight", [1, 0]],
]);

const inside = (target: EventTarget | null, selector: string): boolean =>
  target instanceof Element && target.closest(selector) !== null;

/** Typing, or working inside a widget with keys of its own. */
const typing = (target: EventTarget | null): boolean =>
  inside(
    target,
    'input, textarea, select, [contenteditable="true"], [role="menu"], [role="dialog"]',
  );

const commandKey = (event: KeyboardEvent, actions: ShortcutActions): boolean => {
  switch (event.key.toLowerCase()) {
    case "z": {
      if (event.shiftKey) {
        actions.redo();
      } else {
        actions.undo();
      }

      return true;
    }

    case "y": {
      actions.redo();

      return true;
    }

    case "d": {
      actions.duplicate();

      return true;
    }

    // Selected words on the page copy as text, as anywhere.
    case "c": {
      return String(window.getSelection()) === "" && actions.copy();
    }

    case "x": {
      actions.cut();

      return true;
    }

    case "v": {
      actions.paste();

      return true;
    }

    default: {
      return false;
    }
  }
};

const plainKey = (event: KeyboardEvent, actions: ShortcutActions): boolean => {
  const arrow = ARROWS.get(event.key);

  if (arrow) {
    const step = event.shiftKey ? 10 : 1;

    return (
      !inside(event.target, '[role="tree"], [role="toolbar"], [role="tablist"], [role="group"]') &&
      actions.nudge(arrow[0] * step, arrow[1] * step)
    );
  }

  switch (event.key) {
    case "Delete":
    case "Backspace": {
      // A held key must not go on to delete the artboard.
      if (!event.repeat) {
        actions.remove();
      }

      return true;
    }

    case "Escape": {
      const popover = document.querySelector(`#${HELP_ID}`);

      // An open popover takes Escape: the selection stays where it is.
      if (popover instanceof HTMLElement && popover.matches(":popover-open")) {
        popover.hidePopover();

        return true;
      }

      return actions.up();
    }

    case "Enter": {
      // Enter presses a focused control.
      if (inside(event.target, "button, a, summary, [role=treeitem]")) {
        return false;
      }

      actions.edit();

      return true;
    }

    case "?": {
      document.querySelector<HTMLElement>(`#${HELP_ID}`)?.togglePopover();

      return true;
    }

    default: {
      return false;
    }
  }
};

/** A press outside the timeline takes the keys back from it. */
export const releaseTimeline = (event: PointerEvent): void => {
  const held = document.activeElement;

  if (
    held instanceof HTMLElement &&
    inside(held, "[data-timeline]") &&
    !inside(event.target, "[data-timeline]")
  ) {
    held.blur();
  }
};

/** Run the shortcut a keydown asks for, unless the person is typing. */
export const onShortcut = (event: KeyboardEvent, actions: ShortcutActions): void => {
  if (event.defaultPrevented || event.altKey || typing(event.target)) {
    return;
  }

  const commanded = event.ctrlKey || event.metaKey;

  // Plain keys belong to the timeline while the focus is in it.
  if (!commanded && inside(event.target, "[data-timeline]")) {
    return;
  }

  const run = commanded ? commandKey : plainKey;

  if (run(event, actions)) {
    event.preventDefault();
  }
};
