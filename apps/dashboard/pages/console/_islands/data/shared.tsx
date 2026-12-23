// Shared chrome for the console data views (D1 editor, R2 browser, DO
// viewer): toasts, breadcrumbs, detail panels, empty states, confirms and
// preview helpers. Kept small and generic on purpose: the three panels
// should look like one product because they render these pieces, not three
// near-copies of them.

import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";
import type { View } from "ilha";
import { alert } from "coatx/alert";
import { button } from "coatx/button";
import {
  breadcrumbItem,
  breadcrumbLink,
  breadcrumbList,
  breadcrumbPage,
  breadcrumbSeparator,
} from "coatx/breadcrumb";
import {
  dialogBackdrop,
  dialogContent,
  dialogDescription,
  dialogFooter,
  dialogHeader,
  dialogTitle,
} from "coatx/dialog";
import { empty, emptyDescription, emptyTitle } from "coatx/empty";
import { toast, toastRegion } from "coatx/toast";
import { colors } from "coatx/tokens.stylex";

import { timeAgo } from "../common.tsx";
import { ui, x } from "../ui.stylex.ts";

const s = stylex.create({
  // coatx's region anchors bottom-right; the data views toast top-right.
  toastPos: {
    position: "fixed",
    top: "1rem",
    right: "1rem",
    bottom: "auto",
    left: "auto",
    zIndex: 100,
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
  },
  crumb: {
    minWidth: 0,
    maxWidth: "12rem",
  },
  detail: {
    display: "flex",
    width: "100%",
    minWidth: 0,
    flexDirection: "column",
    gap: "0.75rem",
    padding: "1rem",
    borderTopWidth: "1px",
    borderTopStyle: "solid",
    borderTopColor: colors.border,
    "@media (min-width: 64rem)": {
      width: "24rem",
      flexShrink: 0,
      borderTopWidth: 0,
      borderInlineStartWidth: "1px",
      borderInlineStartStyle: "solid",
      borderInlineStartColor: colors.border,
    },
  },
});

/** One transient confirmation (top-right, auto-hides). */
export interface Toast {
  id: number;
  text: string;
}

/** Toast state for one panel; `notify` shows a message for four seconds. */
export const useToasts = () => {
  const toasts = atom<Toast[]>([]);
  // Plain closure counter: the tuple this returns is fresh per component
  // instance, so no cross-instance id sharing.
  let next = 0;

  const notify = (text: string) => {
    next += 1;
    const id = next;
    toasts.set([...toasts(), { id, text }]);
    window.setTimeout(() => {
      toasts.set(toasts().filter((toast) => toast.id !== id));
    }, 4000);
  };

  return { notify, toasts };
};

export const Toaster = ({ toasts }: { toasts: Toast[] }) => (
  <div class={`${toastRegion()} ${x(s.toastPos)}`}>
    {toasts.map((toastItem) => (
      <div key={String(toastItem.id)} class={toast({ variant: "success" })}>
        {toastItem.text}
      </div>
    ))}
  </div>
);

/** One breadcrumb step: a button when it leads somewhere, text when it is
 * the page the viewer is on. */
export interface Crumb {
  label: string;
  onPick?: () => void;
}

export function DataBreadcrumb({ crumbs }: { crumbs: Crumb[] }) {
  return (
    <nav aria-label="Breadcrumb" class={x(ui.minW0)}>
      <ol class={breadcrumbList()}>
        {crumbs.map((crumb, index) => (
          <li key={index} class={breadcrumbItem()}>
            {index > 0 ? (
              <span aria-hidden="true" class={breadcrumbSeparator()}>
                /
              </span>
            ) : null}
            {crumb.onPick ? (
              <button
                type="button"
                class={`${breadcrumbLink()} ${x(ui.truncate, s.crumb)}`}
                title={crumb.label}
                onclick={crumb.onPick}
              >
                {crumb.label}
              </button>
            ) : (
              <span
                aria-current="page"
                class={`${breadcrumbPage()} ${x(ui.truncate, s.crumb)}`}
                title={crumb.label}
              >
                {crumb.label}
              </span>
            )}
          </li>
        ))}
      </ol>
    </nav>
  );
}

/** The right-hand detail column shared by the R2 and DO views: a titled
 * panel that sits beside the list on wide screens and stacks below it on
 * narrow ones. */
export function DetailPanel({ children, title }: { children?: View; title: string }) {
  return (
    <aside aria-label="Details" class={x(s.detail)}>
      <h2 class={x(ui.m0, ui.minW0, ui.truncate, ui.textSm, ui.fontSemibold)} title={title}>
        {title}
      </h2>
      {children}
    </aside>
  );
}

/** The empty-list body: what is missing, why, and how to fill it. */
export function DataEmptyState({
  action,
  hint,
  title,
}: {
  action?: View;
  hint: string;
  title: string;
}) {
  return (
    <div class={empty()}>
      <h3 class={emptyTitle()}>{title}</h3>
      <p class={emptyDescription()}>{hint}</p>
      {action}
    </div>
  );
}

/** Destructive confirm in a conditionally rendered dialog: one sentence of
 * consequence, Delete + Cancel. Rendered conditionally (no dialog API, no
 * refs), so it stays CSP-clean. */
export function ConfirmModal({
  busy,
  busyLabel,
  confirmLabel,
  consequence,
  error,
  onCancel,
  onConfirm,
  title,
}: {
  busy: boolean;
  /** Busy button text; defaults to "Deleting…". */
  busyLabel?: string;
  /** Confirm button text; defaults to "Delete". */
  confirmLabel?: string;
  consequence: string;
  /** Failure from the confirmed action, rendered inside the dialog. */
  error?: string;
  onCancel: () => void;
  onConfirm: () => void;
  title: string;
}) {
  return (
    <div class={dialogBackdrop()} role="dialog" aria-modal="true" aria-label={title}>
      <div class={dialogContent({ size: "sm" })}>
        <div class={dialogHeader()}>
          <h3 class={dialogTitle()}>{title}</h3>
          <p class={dialogDescription()}>{consequence}</p>
        </div>
        {error === undefined || error === "" ? null : (
          <div class={alert({ variant: "destructive" })} role="alert">
            <span>{error}</span>
          </div>
        )}
        <div class={dialogFooter()}>
          <button
            type="button"
            class={button({ variant: "ghost", disabled: busy })}
            disabled={busy}
            onclick={onCancel}
          >
            Cancel
          </button>
          <button
            type="button"
            class={button({ variant: "destructive", disabled: busy })}
            disabled={busy}
            onclick={onConfirm}
          >
            {busy ? (busyLabel ?? "Deleting…") : (confirmLabel ?? "Delete")}
          </button>
        </div>
      </div>
    </div>
  );
}

/** Human sizes, one spelling everywhere (`12 KB`, `3.1 MB`). */
export function formatBytes(n: number): string {
  if (!Number.isFinite(n) || n < 0) {
    return "—";
  }
  if (n < 1024) {
    return `${n} B`;
  }
  const units = ["KB", "MB", "GB", "TB"];
  let value = n / 1024;
  let unit = units[0];
  for (const next of units) {
    unit = next;
    if (value < 1024 || next === "TB") {
      break;
    }
    value /= 1024;
  }
  const text = value >= 100 ? String(Math.round(value)) : value.toFixed(1).replace(/\.0$/, "");
  return `${text} ${unit}`;
}

/** Short local date-time for timestamp hints (D1 cells and the row editor
 * pass a `Date`; R2 passes the ISO string straight from S3). */
export function formatDateTime(value: Date | string): string {
  const date = typeof value === "string" ? new Date(value) : value;
  if (Number.isNaN(date.getTime())) {
    return typeof value === "string" ? value : String(value);
  }
  return date.toLocaleString(undefined, {
    year: "numeric",
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

export function formatAgo(iso: string): string {
  const ms = Date.parse(iso);
  if (Number.isNaN(ms)) {
    return iso;
  }
  return timeAgo(ms);
}

/** Parse an unknown thrown value into a display message. */
export function errorMessage(error: unknown): string {
  if (error instanceof Error && error.message) {
    return error.message;
  }
  return String(error);
}

/** What the R2 detail panel can show for one object. */
export type PreviewKind = "image" | "text" | "binary";

export function previewKind(contentType: string | null): PreviewKind {
  if (contentType?.startsWith("image/")) {
    return "image";
  }
  if (
    contentType?.startsWith("text/") ||
    contentType?.includes("json") ||
    contentType?.includes("xml")
  ) {
    return "text";
  }
  return "binary";
}

/** Pretty-print a JSON body for a preview; non-JSON text is left as it is. */
export function prettyJson(text: string): string {
  try {
    return JSON.stringify(JSON.parse(text), null, 2);
  } catch {
    return text;
  }
}
