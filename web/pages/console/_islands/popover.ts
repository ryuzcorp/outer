// Shared popover/menu behaviour for the console.
//
// Every dropdown, menu and details-popover in the console follows one
// contract:
//   - only one popover is open at a time (opening one closes the rest),
//   - it closes on outside pointer down, on Escape (focus returns to the
//     trigger), on selecting an item, and on route change,
//   - it never renders outside the viewport (flip/shift via CSS, with the
//     placement math below for the cases CSS cannot cover).
//
// Shell dropdowns (rail create/account menus) are state-driven; D1 filter
// and sort are native `<details>` popovers (the stack's preferred pattern:
// no dependency, top-layer-free, works without JS for the toggle itself).
// This module is framework-free so `bun test` can cover the pure parts.
export type PopoverName = string;

/**
 * Single-open toggle for state-driven menus: opening one closes any
 * other; activating the open one closes it. Generic over the menu-name
 * union so callers keep their narrow state type.
 */
export function togglePopover<Name extends string>(
  current: Name | null,
  name: Name,
): Name | null {
  return current === name ? null : name;
}
/**
 * ARIA state attribute value. Ilha's attribute writer renders boolean
 * props as empty-string attributes (`true` → `""`) and removes them for
 * `false` — wrong for `aria-expanded`/`aria-pressed`/`aria-selected`,
 * which need literal `"true"`/`"false"`. Every boolean ARIA state in the
 * console goes through here (covered in `popover.test.ts`).
 */
export function ariaState(on: boolean): "true" | "false" {
  return on ? "true" : "false";
}

interface Box {
  top: number;
  left: number;
  bottom: number;
  right: number;
  width: number;
  height: number;
}

export interface Viewport {
  width: number;
  height: number;
}

export interface Placement {
  /** True when the menu must open above the trigger (no room below). */
  above: boolean;
  /**
   * Max menu height in px so the menu fits the viewport on short
   * screens; null when the natural height fits.
   */
  maxHeight: number | null;
}

/**
 * Viewport-safe placement for a trigger-anchored menu: flip above when
 * the menu would run below the viewport, and cap the height (the menu
 * scrolls) when neither side fits. Horizontal shift is declarative CSS
 * (`right: 0` / `max-width: 92vw` on the menu); only the vertical flip
 * needs measuring. Pure math, no DOM: fully unit-testable.
 */
export function placePopover(
  trigger: Box,
  menuHeight: number,
  viewport: Viewport,
  margin = 8,
): Placement {
  const roomBelow = viewport.height - trigger.bottom - margin;
  const roomAbove = trigger.top - margin;
  if (menuHeight <= roomBelow) {
    return { above: false, maxHeight: null };
  }
  if (menuHeight <= roomAbove) {
    return { above: true, maxHeight: null };
  }
  // Neither side fits: open where there is more room and scroll.
  const above = roomAbove >= roomBelow;
  const room = Math.max(roomAbove, roomBelow);
  return { above, maxHeight: Math.max(96, Math.floor(room)) };
}

/** Minimal container shape: anything with `contains` (Element or stub). */
interface Container {
  contains(node: unknown): boolean;
}

/**
 * True when an event target falls outside a container (null container
 * counts as outside; a null target counts as outside so dismiss paths
 * fail closed).
 */
export function isOutside(
  target: EventTarget | null,
  container: Container | null,
): boolean {
  if (!target || !container) {
    return true;
  }
  return !container.contains(target);
}

/** All open popover-`<details>` in a scope (default: the document). */
export function openDetailsPopovers(
  scope?: ParentNode | null,
): HTMLDetailsElement[] {
  const root: ParentNode | null | undefined =
    scope ?? (typeof document !== "undefined" ? document : null);
  if (!root) {
    return [];
  }
  return Array.from(root.querySelectorAll("details[data-popover][open]"));
}

/** Keep a popover `<summary>`'s `aria-expanded` in sync with its `<details>`. */
export function syncPopoverSummary(details: HTMLDetailsElement): void {
  const summary = details.querySelector("summary");
  if (summary) {
    summary.setAttribute("aria-expanded", details.open ? "true" : "false");
  }
}

/** Anything focusable (Element or stub with `focus`). */
export interface Focusable {
  focus(): void;
}

function isFocusable(node: unknown): node is Focusable {
  return (
    typeof node === "object" &&
    node !== null &&
    "focus" in node &&
    typeof node.focus === "function"
  );
}

/**
 * Close every open popover-`<details>` in scope, except `except`.
 * Returns the trigger summary of the last closed popover so callers can
 * return focus to it.
 */
export function closeDetailsPopovers(
  scope?: ParentNode | null,
  except?: HTMLDetailsElement | null,
): Focusable | null {
  let focus: Focusable | null = null;
  for (const details of openDetailsPopovers(scope)) {
    if (except && details === except) {
      continue;
    }
    details.removeAttribute("open");
    syncPopoverSummary(details);
    const summary: unknown = details.querySelector("summary");
    if (isFocusable(summary)) {
      focus = summary;
    }
  }
  return focus;
}

/**
 * Shared toggle handler for `<details data-popover>`: syncs
 * `aria-expanded`, enforces single-open, and announces the opening so the
 * shell can close its own menus (see `announcePopoverOpened`). Wire as
 * `ontoggle={(e) => onPopoverToggle(e)}`.
 */
export function onPopoverToggle(event: Event): void {
  const details = event.target as HTMLDetailsElement | null;
  if (!details || details.tagName !== "DETAILS") {
    return;
  }
  syncPopoverSummary(details);
  if (details.open) {
    const scope = details.getRootNode() as ParentNode | null;
    closeDetailsPopovers(scope, details);
    announcePopoverOpened();
  }
}

/** Event the shell listens for: a details-popover opened, so shell menus close. */
export const POPOVER_OPENED_EVENT = "outer:popover-opened";

export function announcePopoverOpened(): void {
  if (typeof document !== "undefined") {
    document.dispatchEvent(new CustomEvent(POPOVER_OPENED_EVENT));
  }
}

const installed = new WeakSet<Document>();

/**
 * Install once-per-document dismiss for `<details data-popover>`:
 * outside pointer down closes them; Escape closes them and returns focus
 * to the trigger summary. Idempotent; safe to call during SSR/prerender
 * (no document there, so it no-ops).
 */
export function installPopoverDismiss(doc?: Document): void {
  const target: Document | undefined =
    doc ?? (typeof document !== "undefined" ? document : undefined);
  if (!target || installed.has(target)) {
    return;
  }
  installed.add(target);
  target.addEventListener(
    "pointerdown",
    (event) => {
      const point = event.target as Element | null;
      for (const details of openDetailsPopovers(target)) {
        if (point && details.contains(point)) {
          continue;
        }
        details.removeAttribute("open");
        syncPopoverSummary(details);
      }
    },
    true,
  );
  target.addEventListener("keydown", (event) => {
    if (event.key !== "Escape") {
      return;
    }
    const open = openDetailsPopovers(target);
    if (open.length === 0) {
      return;
    }
    const last = open[open.length - 1];
    last.removeAttribute("open");
    syncPopoverSummary(last);
    const summary: unknown = last.querySelector("summary");
    if (isFocusable(summary)) {
      summary.focus();
    }
  });
}
