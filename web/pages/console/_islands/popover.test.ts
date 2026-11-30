// Shared popover behaviour: single-open toggling, viewport-safe
// placement math, outside detection, and ARIA state strings.
import { describe, expect, test } from "bun:test";

import {
  ariaState,
  closeDetailsPopovers,
  isOutside,
  onPopoverToggle,
  openDetailsPopovers,
  placePopover,
  syncPopoverSummary,
  togglePopover,
} from "./popover.ts";

describe("ariaState", () => {
  test("renders literal true/false strings (Ilha blanks booleans)", () => {
    expect(ariaState(true)).toBe("true");
    expect(ariaState(false)).toBe("false");
  });
});

describe("togglePopover", () => {
  test("opening from closed returns the name", () => {
    expect(togglePopover(null, "account")).toBe("account");
  });

  test("activating the open one closes it", () => {
    expect(togglePopover("account", "account")).toBeNull();
  });

  test("opening another switches (only one open at a time)", () => {
    expect(togglePopover("create", "account")).toBe("account");
  });
});

describe("placePopover", () => {
  const viewport = { width: 1280, height: 720 };

  test("fits below: opens below with no cap", () => {
    const trigger = { top: 600, left: 8, bottom: 644, right: 52, width: 44, height: 44 };
    expect(placePopover(trigger, 60, viewport)).toEqual({
      above: false,
      maxHeight: null,
    });
  });

  test("no room below, room above: flips above", () => {
    const trigger = { top: 600, left: 8, bottom: 644, right: 52, width: 44, height: 44 };
    expect(placePopover(trigger, 200, viewport)).toEqual({
      above: true,
      maxHeight: null,
    });
  });

  test("short viewport: opens where there is more room and caps the height", () => {
    const small = { width: 390, height: 300 };
    const trigger = { top: 200, left: 8, bottom: 244, right: 52, width: 44, height: 44 };
    const placed = placePopover(trigger, 400, small);
    // Room above (192) beats room below (48): flip and scroll.
    expect(placed.above).toBe(true);
    expect(placed.maxHeight).toBe(192);
  });

  test("short viewport, trigger near the top: opens below and caps", () => {
    const small = { width: 390, height: 300 };
    const trigger = { top: 8, left: 8, bottom: 52, right: 52, width: 44, height: 44 };
    const placed = placePopover(trigger, 400, small);
    expect(placed.above).toBe(false);
    expect(placed.maxHeight).toBe(240);
  });
});

// Minimal details/summary stand-ins: only the surface the helpers use.
function fakeDetails(open: boolean) {
  const summary = {
    attrs: { "aria-expanded": open ? "true" : "false" } as Record<string, string>,
    setAttribute(k: string, v: string) {
      this.attrs[k] = v;
    },
  };
  const details = {
    tagName: "DETAILS",
    open,
    summary,
    removeAttribute(k: string) {
      if (k === "open") {
        this.open = false;
      }
    },
    querySelector(sel: string) {
      return sel === "summary" ? this.summary : null;
    },
  };
  return { details, summary };
}

describe("details helpers", () => {
  test("openDetailsPopovers lists only the open ones in scope", () => {
    const open = fakeDetails(true);
    const closed = fakeDetails(false);
    const scope = {
      querySelectorAll: (_sel: string) =>
        [open.details, closed.details].filter((d) => d.open),
    };
    expect(openDetailsPopovers(scope as unknown as ParentNode)).toEqual([
      open.details,
    ]);
  });

  test("syncPopoverSummary mirrors the open state", () => {
    const closed = fakeDetails(false);
    syncPopoverSummary(closed.details as unknown as HTMLDetailsElement);
    expect(closed.summary.attrs["aria-expanded"]).toBe("false");
    closed.details.open = true;
    syncPopoverSummary(closed.details as unknown as HTMLDetailsElement);
    expect(closed.summary.attrs["aria-expanded"]).toBe("true");
  });

  test("closeDetailsPopovers closes all but the exception", () => {
    const keep = fakeDetails(true);
    const shut = fakeDetails(true);
    const scope = {
      querySelectorAll: (_sel: string) =>
        [keep.details, shut.details].filter((d) => d.open),
    };
    closeDetailsPopovers(
      scope as unknown as ParentNode,
      keep.details as unknown as HTMLDetailsElement,
    );
    expect(keep.details.open).toBe(true);
    expect(shut.details.open).toBe(false);
    expect(shut.summary.attrs["aria-expanded"]).toBe("false");
  });

  test("onPopoverToggle ignores non-details targets", () => {
    expect(() =>
      onPopoverToggle({ target: { tagName: "DIV" } } as unknown as Event),
    ).not.toThrow();
  });
});
