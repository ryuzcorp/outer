// ⌘K palette behavior (spec §13.1): groups, recents, substring ranking
// and runnable actions for the command palette. This module stays free
// of StyleX and ui-sdk parts so `bun test` can import it without the
// babel plugin; `./palette-view.tsx` owns the Dialog + command rendering.
import { ACCOUNT_TABS, DATA_VIEWS, VIEWS, type AccountTabId, type Route, type ViewId } from "./common.tsx";
import { ADMIN_VIEWS } from "./admin-views.ts";
import type { ConsoleApp } from "./api.ts";
import type { AnyAction } from "./actions/index.ts";
import { allActions } from "./actions/index.ts";
import { type ExecuteContext } from "./webmcp.ts";

export interface PaletteProps {
  apps: ConsoleApp[];
  slug: string | null;
  view: ViewId;
  isAdmin: boolean;
  onNavigate: (next: Partial<Route>) => void;
  execCtx: ExecuteContext;
  onMutated: () => void;
  onClose: () => void;
}

export type PaletteItem =
  | { kind: "app"; key: string; title: string; sub: string }
  | { kind: "view"; key: string; title: string; sub: string; view: ViewId; acctab?: AccountTabId }
  | {
      kind: "action";
      key: string;
      title: string;
      sub: string;
      action: AnyAction;
      runnable: boolean;
    };

export interface ItemGroup {
  title: string;
  items: PaletteItem[];
}

/** Navigation primitives live in the Apps/Views sections, not Actions. */
const EXCLUDED_FROM_PALETTE: Record<string, true> = { open_app: true, open_view: true };

/**
 * Palette-runnable: every required input comes from context (the current
 * slug/app) or nothing is required at all. Everything else navigates to
 * its view instead of guessing arguments.
 */
export function isRunnable(action: AnyAction): boolean {
  const schema = action.inputSchema as { required?: unknown };
  const required = Array.isArray(schema.required) ? schema.required : [];
  return required.every((name) => name === "slug" || name === "app");
}

/** Where an action that needs real input sends the user. Account actions
 * land on the matching hub tab. */
export interface ActionTarget {
  view: ViewId;
  acctab?: AccountTabId;
}

const ACTION_TARGETS: Record<string, ActionTarget> = {
  set_visibility: { view: "settings" },
  rename_app: { view: "settings" },
  delete_app: { view: "settings" },
  add_collaborator: { view: "settings" },
  remove_collaborator: { view: "settings" },
  add_domain: { view: "settings" },
  set_secret: { view: "secrets" },
  unset_secret: { view: "secrets" },
  rollback: { view: "deploys" },
  create_api_key: { view: "account", acctab: "connections" },
  revoke_connection: { view: "account", acctab: "connections" },
  revoke_api_key: { view: "account", acctab: "connections" },
  delete_account: { view: "account", acctab: "account" },
  sign_out_others: { view: "account", acctab: "account" },
  update_alert_prefs: { view: "account", acctab: "account" },
  create_checkout: { view: "account", acctab: "usage" },
  create_portal: { view: "account", acctab: "usage" },
  resolve_error: { view: "errors" },
  ignore_error: { view: "errors" },
  reopen_error: { view: "errors" },
  bulk_triage: { view: "errors" },
  error_detail: { view: "errors" },
  query_logs: { view: "logs" },
  list_errors: { view: "errors" },
  d1_databases: { view: "d1" },
  d1_tables: { view: "d1" },
  d1_schema: { view: "d1" },
  d1_rows: { view: "d1" },
  d1_write: { view: "d1" },
  d1_delete_rows: { view: "d1" },
  r2_list_buckets: { view: "r2" },
  r2_list: { view: "r2" },
  r2_file: { view: "r2" },
  r2_delete: { view: "r2" },
  r2_upload: { view: "r2" },
  do_list_classes: { view: "do" },
  do_list_instances: { view: "do" },
  do_probe: { view: "do" },
  code_list_files: { view: "code" },
  code_read_file: { view: "code" },
  code_compare: { view: "code" },
  moderation_queue: { view: "admin" },
  admin_stats: { view: "admin" },
  admin_review: { view: "admin" },
  admin_suspend_app: { view: "admin" },
  admin_restore_app: { view: "admin" },
  admin_ban_account: { view: "admin" },
};

export function actionTarget(action: AnyAction): ActionTarget {
  return ACTION_TARGETS[action.name] ?? { view: "overview" };
}

export function actionView(action: AnyAction): ViewId {
  return actionTarget(action).view;
}

/** After navigating, focus the field the action needs. Polled: the view renders after its data loads. */
export function focusWhenReady(selectors: string[], clickText?: string): void {
  let tries = 0;
  const tick = (): void => {
    tries += 1;
    if (clickText && !document.querySelector('[role="dialog"][aria-label="Change name"]')) {
      const buttons = Array.from(document.querySelectorAll("button"));
      const opener = buttons.find((b) => b.textContent?.includes(clickText));
      opener?.click();
    }
    for (const select of selectors) {
      const element = document.querySelector(select);
      if (element instanceof HTMLElement) {
        element.focus();
        return;
      }
    }
    if (tries < 25) {
      window.setTimeout(tick, 100);
    }
  };
  window.setTimeout(tick, 50);
}

export const FOCUS: Record<string, { selectors: string[]; clickText?: string }> = {
  set_secret: {
    selectors: ['section[aria-label="Add secret"] input[placeholder="API_KEY"]'],
  },
  rename_app: {
    selectors: ['[role="dialog"][aria-label="Change name"] input'],
    clickText: "Change name",
  },
  add_domain: {
    selectors: ['section[aria-label="Custom domain"] input[placeholder="shop.example.com"]'],
  },
};
/** Substring match on title + keywords; earlier title hits rank first. -1 misses. */
export function matchScore(haystack: string, query: string): number {
  const text = haystack.toLowerCase();
  const tokens = query.toLowerCase().split(/\s+/).filter((t) => t.length > 0);
  if (tokens.length === 0) {
    return 0;
  }
  let score = 0;
  for (const token of tokens) {
    const at = text.indexOf(token);
    if (at === -1) {
      return -1;
    }
    score += at === 0 ? 0 : at;
  }
  return score;
}

export function buildGroups(props: PaletteProps): ItemGroup[] {
  const appItems: PaletteItem[] = props.apps.map((a) => ({
    kind: "app" as const,
    key: `app:${a.slug}`,
    title: a.slug,
    sub: `${a.status}${a.role === "collaborator" ? " · shared" : ""}`,
  }));
  const appViewItems: PaletteItem[] =
    props.slug === null
      ? []
      : [...VIEWS, ...DATA_VIEWS].map((v) => ({
          kind: "view" as const,
          key: `view:${v.id}`,
          title: v.label,
          sub: `Go to ${v.label} in ${props.slug}`,
          view: v.id as ViewId,
        }));
  const accountItems: PaletteItem[] = ACCOUNT_TABS.map((t) => ({
    kind: "view" as const,
    key: `view:${t.id}`,
    title: t.label,
    sub: `Go to ${t.label}`,
    view: "account" as ViewId,
    acctab: t.id as AccountTabId,
  }));
  if (props.isAdmin) {
    for (const entry of ADMIN_VIEWS) {
      accountItems.push({
        kind: "view" as const,
        key: `view:${entry.id}`,
        title: entry.label,
        sub: `Go to ${entry.label}`,
        view: entry.id as ViewId,
      });
    }
  }
  const actionItems: PaletteItem[] = allActions
    .filter((a) => !EXCLUDED_FROM_PALETTE[a.name] && (!a.adminOnly || props.isAdmin))
    .map((action) => {
      const runnable = isRunnable(action);
      const target = actionTarget(action);
      const targetLabel =
        target.acctab !== undefined
          ? (ACCOUNT_TABS.find((t) => t.id === target.acctab)?.label ?? target.view)
          : target.view;
      return {
        kind: "action" as const,
        key: `action:${action.name}`,
        title: action.title,
        sub: runnable
          ? `Run on ${props.slug ?? "the current app"}`
          : `Open ${targetLabel}`,
        action,
        runnable,
      };
    });
  return [
    { title: "Apps", items: appItems },
    { title: "Views", items: appViewItems },
    { title: "Account", items: accountItems },
    { title: "Actions", items: actionItems },
  ];
}

const RECENT_KEY = "outer-palette-recent";
const MAX_RECENT = 5;

export interface RecentEntry {
  kind: string;
  key: string;
}

export function loadRecents(): RecentEntry[] {
  try {
    const raw = window.localStorage.getItem(RECENT_KEY);
    const parsed: unknown = raw ? JSON.parse(raw) : [];
    if (!Array.isArray(parsed)) {
      return [];
    }
    return (parsed as RecentEntry[]).filter(
      (e) => e && typeof e.kind === "string" && typeof e.key === "string",
    );
  } catch {
    return [];
  }
}

export function saveRecent(entry: RecentEntry): void {
  const rest = loadRecents().filter((e) => e.key !== entry.key);
  try {
    window.localStorage.setItem(
      RECENT_KEY,
      JSON.stringify([entry, ...rest].slice(0, MAX_RECENT)),
    );
  } catch {
    // Private mode: recents just don't persist.
  }
}

export function summarize(value: unknown): string {
  const text =
    typeof value === "string" ? value : JSON.stringify(value, null, 2) ?? "";
  return text.length > 2000 ? `${text.slice(0, 2000)}\n…(truncated)` : text;
}

/** Empty-query listing: Recents first (when any), then every group in group
 * order with nothing hidden or re-scored. Recent items leave their own
 * groups so keys stay unique. */
export function emptyQueryEntries(
  groups: ItemGroup[],
  recents: RecentEntry[],
): { group: string; item: PaletteItem }[] {
  const all = groups.flatMap((g) =>
    g.items.map((item) => ({ group: g.title, item })),
  );
  if (recents.length === 0) {
    return all;
  }
  const byKey = new Map(all.map((entry) => [entry.item.key, entry] as const));
  const seen = new Set<string>();
  const recentEntries: { group: string; item: PaletteItem }[] = [];
  for (const recent of recents) {
    const entry = byKey.get(recent.key);
    if (entry !== undefined && !seen.has(recent.key)) {
      seen.add(recent.key);
      recentEntries.push({ group: "Recents", item: entry.item });
    }
  }
  if (recentEntries.length === 0) {
    return all;
  }
  return [
    ...recentEntries,
    ...all.filter((entry) => !seen.has(entry.item.key)),
  ];
}

/** Search across groups: every group's hits stay together in group
 * order, ranked by score within the group, so headers never repeat. */
export function searchEntries(
  groups: ItemGroup[],
  q: string,
): { group: string; item: PaletteItem }[] {
  const order = new Map(groups.map((g, i) => [g.title, i] as const));
  const scored = groups.flatMap((g) =>
    g.items.map((item) => ({ group: g.title, item })),
  );
  return scored
    .map((entry) => ({
      entry,
      score: matchScore(
        `${entry.item.title} ${entry.item.key} ${entry.item.sub}`,
        q,
      ),
    }))
    .filter((s) => s.score >= 0)
    .sort(
      (a, b) =>
        (order.get(a.entry.group) ?? 0) - (order.get(b.entry.group) ?? 0) ||
        a.score - b.score,
    )
    .map((s) => s.entry);
}
