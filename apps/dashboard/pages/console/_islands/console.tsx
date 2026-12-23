// Console shell: rail (app picker) + sidebar (app views) + main panel.
// Ported from Noite's apps/[id].tsx + $lib/app-detail/{shell,panel}.tsx —
// tabs ride `?t=`, the range rides `?r=` (24/168/720 h), the URL carries
// `?app=<slug>` too (one static shell for every runtime slug), components
// remount per app id, and every panel shows skeletons, empty states,
// relative times with absolute titles, and copy buttons. Noite's SSE
// stream-hub is NOT ported: the visible view polls every ~10 s.
//
// Chrome styling: coatx recipes for controls (button/badge/alert/
// skeleton/kbd/avatar/menu/popover/dialog), the shared `ui` atoms plus
// the file-local `shell` block below for layout, and `console.css` only
// for fonts, layers, `[data-tip]` tooltips and document defaults.
import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";
import { watch } from "ilha";
import { Dialog, DialogBackdrop, DialogContent } from "@ilha/ui-sdk/dialog";
import { Popover, PopoverContent, PopoverTrigger } from "@ilha/ui-sdk/popover";
import { alert } from "coatx/alert";
import { avatar, avatarFallback } from "coatx/avatar";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { dialogBackdrop, dialogContent, dialogFooter } from "coatx/dialog";
import { kbd } from "coatx/kbd";
import { menuItem, menuLabel } from "coatx/menu";
import { popoverContent } from "coatx/popover";
import { segmentedControl, segmentedControlItem } from "coatx/segmented-control";
import { skeleton } from "coatx/skeleton";
import { tabsList, tabsTab } from "coatx/tabs";
import { colors } from "coatx/tokens.stylex";
import { applyMode, resolveMode, statusTokens, type ConsoleMode } from "./theme.stylex.ts";
import { ui, x } from "./ui.stylex.ts";

import {
  api,
  mergeActionsPoll,
  type ActionsPage,
  type AccountSummary,
  type ApiKeysSummary,
  type AppDetail,
  type CollaboratorsSummary,
  type ConnectionsSummary,
  type ConsoleApp,
  type DomainsSummary,
  type ErrorsSummary,
  type LogLine,
  type MetricsSummary,
  type SecretsSummary,
  when,
} from "./api.ts";
import type { AdminStats, ModerationQueue } from "./actions/admin-moderation.ts";
import { fetchTelemetry, type TelemetrySummary } from "./views/telemetry.tsx";
import {
  AccountIcon,
  ActionsIcon,
  CloseIcon,
  CodeIcon,
  CollapseIcon,
  DatabaseIcon,
  DeploysIcon,
  DocsIcon,
  ErrorsIcon,
  ExpandIcon,
  LogsIcon,
  MenuIcon,
  MetricsIcon,
  OverviewIcon,
  PlusIcon,
  SearchIcon,
  SecretsIcon,
  SettingsIcon,
  ShieldIcon,
  SignOutIcon,
} from "./icons.tsx";
import {
  ActionsView,
  AdminView,
  DeploysView,
  EmptyState,
  MetricsView,
  OverviewView,
  SecretsView,
  SettingsView,
} from "./views.tsx";
import { CodeView } from "./views/code.tsx";
import { D1Nav, D1View } from "./views/d1.tsx";
import { AdminAllAppsCard } from "./views/admin-apps.tsx";
import { AdminUsersCard } from "./views/admin-users.tsx";

import type { ConsoleBridge } from "./actions/settings.ts";
import { AdminSectionNav } from "./admin-nav.tsx";
import { domainActions } from "./actions/domains.ts";
import { Palette } from "./palette-view.tsx";
import {
  ariaState,
  closeDetailsPopovers,
  installPopoverDismiss,
  POPOVER_OPENED_EVENT,
} from "./popover.ts";
import {
  createConfirmHandler,
  syncWebMcp,
  type ConfirmEntry,
  type ExecuteContext,
} from "./webmcp.ts";
import { secretsActions } from "./actions/secrets.ts";
import { ErrorsView } from "./views/errors.tsx";
import { LogsView } from "./views/logs.tsx";
import { AccountView, ConnectionsView, UsageView } from "./views/account.tsx";

import {
  emptyRegistry,
  sameKey,
  settleFetch,
  staleMessage,
  startFetch,
  type DataKey,
  type Registry,
  type ResourceId,
} from "./state.ts";
import { swr } from "./swr.ts";
import {
  ACCOUNT_TABS,
  CopyButton,
  DATA_VIEWS,
  RANGES,
  VIEWS,
  canOpenApp,
  hrefFor,
  linkTo,
  mergeRoute,
  readRoute,
  routeUrl,
  type ActionsPanel,
  type Panel,
  type Route,
  type ViewId,
} from "./common.tsx";
import { DoView } from "./data/do/view.tsx";
import { R2View } from "./data/r2/view.tsx";

// --- Shared bits -------------------------------------------------------------

function monogram(slug: string): string {
  const clean = slug.replace(/[^a-z0-9]/gi, "");
  return (clean.slice(0, 1) || "?").toUpperCase();
}

// Status tones: coatx `badge` carries the pill shape; the tone is a shared
// `ui` text atom over the status tokens (coatx ships no per-status badge
// variants). Rail dots are file-local circles below. Both return raw styles
// (never resolved strings): call sites merge them with the base style in
// one `x()` call, so the tone deterministically wins over the base.
function statusTone(status: string): stylex.CompiledStyles {
  if (status === "success" || status === "running" || status === "ok") {
    return ui.successText;
  }
  if (
    status === "building" ||
    status === "deploying" ||
    status === "reviewing" ||
    status === "queued"
  ) {
    return ui.infoText;
  }
  if (status === "failed" || status === "error" || status === "blocked") {
    return ui.dangerText;
  }
  if (status === "expired" || status === "stopped") {
    return ui.warningText;
  }
  return ui.mutedText;
}

// Rail status dot tone (background twin of `statusTone` above).
function dotTone(status: string): stylex.CompiledStyles {
  if (status === "success" || status === "running" || status === "ok") {
    return shell.dotOk;
  }
  if (
    status === "building" ||
    status === "deploying" ||
    status === "reviewing" ||
    status === "queued" ||
    status === "expired" ||
    status === "stopped"
  ) {
    return shell.dotBusy;
  }
  if (status === "failed" || status === "error" || status === "blocked") {
    return shell.dotBad;
  }
  return shell.dotIdle;
}

// Shell chrome layout. Component styling is coatx recipes at the call
// sites; this block owns only what recipes cannot: the app frame, the
// rail, the responsive sidebar/drawer, and one-off menu/dialog widths.
// The app layer sits above the nested `coatx` layer, so responsive
// `display` rules here win over recipe displays (that is how the mobile
// tab row and the desktop-only collapse buttons hide).
const shell = stylex.create({
  // App frame: rail + content side by side; phones stack the rail on top
  // as a horizontal snap row (the scroller keeps the active tile in view).
  app: {
    display: "flex",
    alignItems: "stretch",
    minHeight: "100dvh",
    backgroundColor: colors.background,
    color: colors.foreground,
    "@media (max-width: 767px)": { flexDirection: "column" },
  },
  rail: {
    display: "flex",
    flexDirection: "column",
    alignItems: "center",
    gap: "0.5rem",
    width: "4rem",
    flexShrink: 0,
    paddingBlock: "0.75rem",
    position: "sticky",
    top: 0,
    height: "100dvh",
    backgroundColor: colors.card,
    borderInlineEndWidth: "1px",
    borderInlineEndStyle: "solid",
    borderInlineEndColor: colors.border,
    "@media (max-width: 767px)": {
      flexDirection: "row",
      width: "100%",
      height: "auto",
      position: "static",
      borderInlineEndWidth: 0,
      borderBottomWidth: "1px",
      borderBottomStyle: "solid",
      borderBottomColor: colors.border,
      paddingInline: "0.75rem",
      paddingBlock: "0.5rem",
    },
  },
  railApps: {
    display: "flex",
    flexDirection: "column",
    alignItems: "center",
    gap: "0.5rem",
    minHeight: 0,
    overflowY: "auto",
    "@media (max-width: 767px)": {
      flexDirection: "row",
      overflowX: "auto",
      overflowY: "visible",
      minWidth: 0,
      flex: "1 1 auto",
    },
  },
  railFoot: {
    display: "flex",
    flexDirection: "column",
    alignItems: "center",
    gap: "0.5rem",
    marginTop: "auto",
    "@media (max-width: 767px)": {
      flexDirection: "row",
      marginTop: 0,
    },
  },
  tile: {
    position: "relative",
    width: "2.75rem",
    height: "2.75rem",
    flexShrink: 0,
    display: "inline-flex",
    alignItems: "center",
    justifyContent: "center",
    borderRadius: "0.875rem",
    color: colors.mutedForeground,
    backgroundColor: "transparent",
    borderWidth: 0,
    cursor: "pointer",
    textDecoration: "none",
    ":hover": {
      backgroundColor: colors.accent,
      color: colors.accentForeground,
    },
  },
  tileActive: {
    backgroundColor: colors.accent,
    color: colors.accentForeground,
  },
  // Status dot pinned inside the tile bounds so the rail never overflows.
  // Above the avatar circle: the avatar paints later in the tile, so
  // without a z-index the dot hides behind it and reads as clipped.
  dot: {
    position: "absolute",
    zIndex: 1,
    top: "0.375rem",
    insetInlineEnd: "0.375rem",
    width: "0.625rem",
    height: "0.625rem",
    borderRadius: "9999px",
    borderWidth: "2px",
    borderStyle: "solid",
    borderColor: colors.card,
    backgroundColor: colors.mutedForeground,
  },
  dotOk: { backgroundColor: statusTokens.success },
  dotBusy: { backgroundColor: statusTokens.warning },
  dotBad: { backgroundColor: colors.destructive },
  dotIdle: { backgroundColor: colors.mutedForeground },
  // Rail account trigger: plain button reset, the avatar recipe inside
  // carries the 44px frame.
  accountBtn: {
    backgroundColor: "transparent",
    borderWidth: 0,
    padding: 0,
    cursor: "pointer",
    borderRadius: "0.875rem",
  },
  // Popover panels have no recipe width; the rail menus size themselves.
  createPop: { width: "16rem" },
  accountPop: { width: "15rem" },
  navList: { listStyle: "none", margin: 0, padding: 0 },
  // Sidebar + content: desktop side-by-side, mobile off-canvas. The
  // closed mobile sidebar is `display: none` (no slide animation), which
  // keeps the drawer RTL-safe.
  drawer: { display: "flex", alignItems: "stretch", flex: "1 1 auto", minWidth: 0 },
  content: {
    display: "flex",
    flexDirection: "column",
    flex: "1 1 auto",
    minWidth: 0,
  },
  main: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
    flex: "1 1 auto",
    minWidth: 0,
    width: "100%",
    maxWidth: "72rem",
    marginInline: "auto",
    padding: "1rem",
  },
  mainHead: {
    display: "flex",
    alignItems: "center",
    gap: "0.5rem",
    minWidth: 0,
  },
  side: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
    width: "17rem",
    flexShrink: 0,
    minWidth: 0,
    minHeight: 0,
    backgroundColor: colors.card,
    borderInlineEndWidth: "1px",
    borderInlineEndStyle: "solid",
    borderInlineEndColor: colors.border,
    padding: "1rem",
    "@media (max-width: 767px)": {
      position: "fixed",
      top: 0,
      bottom: 0,
      insetInlineStart: 0,
      zIndex: 40,
      display: "none",
    },
  },
  sideDesktopHidden: {
    "@media (min-width: 768px)": { display: "none" },
  },
  sideMobileOpen: {
    "@media (max-width: 767px)": { display: "flex" },
  },
  scrim: {
    position: "fixed",
    top: 0,
    bottom: 0,
    insetInlineStart: 0,
    insetInlineEnd: 0,
    zIndex: 30,
    display: "none",
    // eslint-disable-next-line coatx/no-hardcoded-color -- photographic dim veil, identical in both themes; no coatx token names this constant
    backgroundColor: "rgba(0, 0, 0, 0.5)",
    borderWidth: 0,
    padding: 0,
    cursor: "pointer",
    "@media (max-width: 767px)": { display: "block" },
  },
  sideHead: {
    display: "flex",
    alignItems: "flex-start",
    justifyContent: "space-between",
    gap: "0.5rem",
    minWidth: 0,
  },
  sideFoot: {
    marginTop: "auto",
    paddingTop: "0.75rem",
    borderTopWidth: "1px",
    borderTopStyle: "solid",
    borderTopColor: colors.border,
  },
  // Desktop-only / mobile-only visibility (the app layer beats recipes).
  onlyDesktop: {
    display: "none",
    "@media (min-width: 768px)": { display: "inline-flex" },
  },
  onlyMobile: {
    display: "inline-flex",
    "@media (min-width: 768px)": { display: "none" },
  },
  onlyMobileBlock: {
    display: "block",
    overflowX: "auto",
    "@media (min-width: 768px)": { display: "none" },
  },
  code: {
    fontFamily: "ui-monospace, SFMono-Regular, Menlo, Consolas, monospace",
    fontSize: "0.75rem",
    lineHeight: "1rem",
    backgroundColor: colors.background,
    color: colors.foreground,
    borderRadius: "0.375rem",
    paddingInline: "0.375rem",
    paddingBlock: "0.125rem",
  },
  codeBlock: {
    fontFamily: "ui-monospace, SFMono-Regular, Menlo, Consolas, monospace",
    fontSize: "0.75rem",
    lineHeight: "1rem",
    backgroundColor: colors.background,
    color: colors.foreground,
    borderRadius: "0.5rem",
    padding: "0.5rem",
    overflowX: "auto",
  },
  link: {
    color: colors.primary,
    textDecoration: "underline",
    textUnderlineOffset: "2px",
  },
  // Boot / error / empty chrome (formerly `.console-*` classes).
  boot: {
    display: "flex",
    flexDirection: "column",
    gap: "1rem",
    padding: "1rem",
    minHeight: "100dvh",
  },
  bootRail: { minHeight: "calc(100dvh - 2rem)" },
  bootMain: { minHeight: "60dvh" },
  center: {
    display: "flex",
    flexDirection: "column",
    alignItems: "center",
    justifyContent: "center",
    gap: "0.75rem",
    textAlign: "center",
    padding: "3rem 1rem",
    minHeight: "60dvh",
    maxWidth: "28rem",
    marginInline: "auto",
  },
  menuBtn: { width: "100%" },
});

// Rail tooltip for the apps list: status, sharing, and the inactivity
// deadline (spec §7.8) when one applies.
function appTip(a: ConsoleApp, sep: string): string {
  const shared = a.role === "collaborator" ? `${sep}Shared` : "";
  const deletes = a.deletes_at != null ? `${sep}deletes ${when(a.deletes_at)}` : "";
  return `${a.slug}${sep}${a.status}${shared}${deletes}`;
}

async function loadActionsPage(slug: string, before: string | null): Promise<ActionsPage> {
  const cursor = before === null ? "" : `&before=${encodeURIComponent(before)}`;
  return api<ActionsPage>(
    `/api/console/apps/${encodeURIComponent(slug)}/actions?limit=20${cursor}`,
  );
}

// --- Shell -------------------------------------------------------------------

const COLLAPSED_KEY = "outer-console-collapsed";

function readCollapsed(): boolean {
  if (typeof window === "undefined") {
    return false;
  }
  return window.localStorage.getItem(COLLAPSED_KEY) === "1";
}

const VIEW_TITLES: Record<ViewId, string> = {
  overview: "Overview",
  metrics: "Metrics",
  actions: "Agent actions",
  deploys: "Deploys",
  code: "Code",
  logs: "Logs",
  errors: "Errors",
  secrets: "Secrets",
  settings: "Settings",
  d1: "D1",
  admin: "Admin",
  "admin-users": "Users",
  "admin-apps": "Apps",
  connections: "Connections & keys",
  usage: "Usage & plan",
  account: "Account",
  r2: "R2",
  do: "Durable Objects",
};

/** Shell UI state: sidebar collapse, mobile drawer, one open menu, expanded deploy rows. */
interface Ui {
  collapsed: boolean;
  drawer: boolean;
  /** The one open rail menu (`create` help or `account`), or null. Single-open by construction. */
  openMenu: "create" | "account" | null;
  expanded: string[];
  paletteOpen: boolean;
}

/** The modal names the target, not just the action: first concrete input wins. */
function confirmTargetOf(input: Record<string, unknown>): string {
  const keys = [
    "slug",
    "app",
    "email",
    "name",
    "prefix",
    "id",
    "fingerprint",
    "sha",
    "bucket",
    "table",
  ];
  for (const key of keys) {
    const value = input[key];
    if (typeof value === "string" && value !== "") {
      return value;
    }
  }
  return "the current app";
}

export function Console() {
  const route = atom<Route>(readRoute());
  const apps = atom<Panel<ConsoleApp[]>>({ kind: "loading" });
  const email = atom("");
  const plan = atom("free");
  // `/api/console/me` has answered: the Upgrade button renders only on a
  // known free plan, never while loading and never for pro.
  const planKnown = atom(false);
  const isAdmin = atom(false);
  const moderationQueue = atom<Panel<ModerationQueue>>({ kind: "loading" });
  const adminStats = atom<Panel<AdminStats>>({ kind: "loading" });
  const telemetry = atom<Panel<TelemetrySummary>>({ kind: "loading" });
  const detail = atom<Panel<AppDetail>>({ kind: "loading" });
  const metrics = atom<Panel<{ hours: number; summary: MetricsSummary }>>({
    kind: "loading",
  });
  const actions = atom<ActionsPanel>({ kind: "loading" });
  const errors = atom<Panel<ErrorsSummary>>({ kind: "loading" });
  const logs = atom<Panel<LogLine[]>>({ kind: "loading" });
  const secrets = atom<Panel<SecretsSummary>>({ kind: "loading" });
  const connections = atom<Panel<ConnectionsSummary>>({ kind: "loading" });
  const apiKeys = atom<Panel<ApiKeysSummary>>({ kind: "loading" });
  const accountSummary = atom<Panel<AccountSummary>>({ kind: "loading" });
  const collaborators = atom<Panel<CollaboratorsSummary>>({ kind: "loading" });
  const domains = atom<Panel<DomainsSummary>>({ kind: "loading" });
  const shellUi = atom<Ui>({
    collapsed: readCollapsed(),
    drawer: false,
    openMenu: null,
    expanded: [],
    paletteOpen: false,
  });
  const pendingConfirm = atom<ConfirmEntry | null>(null);
  // A fingerprint picked in Logs ("View issue"): the Errors view consumes
  // it on mount and expands it. Owned here, passed down as props.
  const pendingJump = atom<string | null>(null);
  // Explicit fetch lifecycle per shell resource (see `state.ts`): the key
  // each loader last started, and whether it is loading/ready/stale/failed.
  // Quiet poll failures flip the state to `stale` without touching the
  // panel, and the shell banners the current view's stale loaders.
  const fetchReg = atom<Registry>(emptyRegistry());
  const bridge: ConsoleBridge = {
    getEmail: () => email(),
    getRoute: () => route(),
    getApps: () => {
      const panel = apps();
      return panel.kind === "ready" ? panel.value : [];
    },
    navigate,
  };
  const webmcpCtx: ExecuteContext = {
    getSlug: () => route().app,
    bridge,
    isAdmin: () => isAdmin(),
    confirm: createConfirmHandler(
      () => pendingConfirm(),
      (next) => pendingConfirm.set(next),
    ),
  };

  // One generation per navigation: late responses from the previous app
  // never repaint the new one (Noite keys its cards per app id instead).
  let epoch = 0;

  // The hub tab label, used in the tab title and both hub headings.
  function hubTitle(r: Route): string {
    return ACCOUNT_TABS.find((t) => t.id === r.acctab)?.label ?? "Account";
  }

  function setTitle(r: Route, app: AppDetail | null): void {
    document.title =
      app && r.app
        ? `${r.app} · ${VIEW_TITLES[r.view]} · Outer console`
        : r.view === "account"
          ? `${hubTitle(r)} · Account · Outer console`
          : isAccountView(r.view)
            ? `${VIEW_TITLES[r.view]} · Outer console`
            : "Console · Outer";
  }

  function loadersFor(
    view: ViewId,
  ): Array<"metrics" | "actions" | "errors" | "logs" | "secrets" | "collaborators" | "domains"> {
    switch (view) {
      case "overview":
        return ["metrics", "actions", "errors"];
      case "metrics":
        return ["metrics"];
      case "actions":
        return ["actions"];
      case "deploys":
      case "code":
      case "d1":
        return [];
      case "logs":
        return ["logs"];
      case "errors":
        return ["errors"];
      case "secrets":
        return ["secrets"];
      case "settings":
        return ["collaborators", "domains"];
      case "account":
      case "admin":
      case "admin-users":
      case "admin-apps":
      case "r2":
      case "do":
        return [];
      default: {
        // Legacy `?t=usage|connections` routes never reach the
        // loaders (readRoute maps them onto the hub), but exhaustiveness
        // here keeps the next added view honest.
        const _exhaustive: "connections" | "usage" = view;
        return [];
      }
    }
  }

  // Request URLs for one app's shell panels: the SWR cache keys.
  function appUrls(slug: string, range: number): Record<ResourceId | "detail", string> {
    const base = `/api/console/apps/${encodeURIComponent(slug)}`;
    return {
      detail: base,
      metrics: `${base}/metrics?hours=${range}`,
      actions: `${base}/actions?limit=20`,
      errors: `${base}/errors`,
      logs: `${base}/logs?limit=100`,
      secrets: `${base}/secrets`,
      collaborators: `${base}/collaborators`,
      domains: `${base}/domains`,
    };
  }

  // Render the target view's cached panels at once (no skeletons), or
  // skeletons on a miss. Returns the resources that hit, so the caller
  // revalidates those quietly instead of flashing loading. Forced
  // (post-write) loads always take the skeleton path.
  function primeViewPanels(
    slug: string,
    view: ViewId,
    range: number,
    force: boolean,
  ): Set<ResourceId> {
    const hits = new Set<ResourceId>();
    const urls = appUrls(slug, range);
    for (const id of loadersFor(view)) {
      switch (id) {
        case "metrics": {
          const hit = force ? null : swr.get<MetricsSummary>(urls.metrics);
          if (hit !== null) {
            hits.add(id);
            metrics.set({ kind: "ready", value: { hours: range, summary: hit } });
          } else {
            metrics.set({ kind: "loading" });
          }
          break;
        }
        case "actions": {
          const hit = force ? null : swr.get<ActionsPage>(urls.actions);
          if (hit !== null) {
            hits.add(id);
            actions.set({
              kind: "ready",
              state: { actions: hit.actions, next: hit.next, loadingMore: false, moreError: null },
            });
          } else {
            actions.set({ kind: "loading" });
          }
          break;
        }
        case "errors": {
          const hit = force ? null : swr.get<ErrorsSummary>(urls.errors);
          if (hit !== null) {
            hits.add(id);
            errors.set({ kind: "ready", value: hit });
          } else {
            errors.set({ kind: "loading" });
          }
          break;
        }
        case "logs": {
          const hit = force ? null : swr.get<LogLine[]>(urls.logs);
          if (hit !== null) {
            hits.add(id);
            logs.set({ kind: "ready", value: hit });
          } else {
            logs.set({ kind: "loading" });
          }
          break;
        }
        case "secrets": {
          const hit = force ? null : swr.get<SecretsSummary>(urls.secrets);
          if (hit !== null) {
            hits.add(id);
            secrets.set({ kind: "ready", value: hit });
          } else {
            secrets.set({ kind: "loading" });
          }
          break;
        }
        case "collaborators": {
          const hit = force ? null : swr.get<CollaboratorsSummary>(urls.collaborators);
          if (hit !== null) {
            hits.add(id);
            collaborators.set({ kind: "ready", value: hit });
          } else {
            collaborators.set({ kind: "loading" });
          }
          break;
        }
        case "domains": {
          const hit = force ? null : swr.get<DomainsSummary>(urls.domains);
          if (hit !== null) {
            hits.add(id);
            domains.set({ kind: "ready", value: hit });
          } else {
            domains.set({ kind: "loading" });
          }
          break;
        }
      }
    }
    return hits;
  }

  // A plain domain read carries no pending TXT token. Keep the instructions
  // the add/refresh response supplied for the same hostname until the claim
  // becomes active or disappears.
  function preserveDomainInstructions(
    previous: Panel<DomainsSummary>,
    fresh: DomainsSummary,
  ): DomainsSummary {
    if (
      previous.kind !== "ready" ||
      previous.value.domains.length === 0 ||
      fresh.domains.length === 0
    ) {
      return fresh;
    }
    const before = previous.value.domains[0];
    const now = fresh.domains[0];
    if (before.hostname !== now.hostname || now.status === "active" || now.txt_records.length > 0) {
      return fresh;
    }
    if (before.txt_records.length === 0) {
      return fresh;
    }
    return {
      ...fresh,
      domains: [
        {
          ...now,
          txt_records: before.txt_records,
          cname_target: now.cname_target || before.cname_target,
        },
      ],
    };
  }

  async function loadViewData(
    slug: string,
    view: ViewId,
    range: number,
    myEpoch: number,
    quiet: boolean,
    force = false,
  ): Promise<void> {
    // One key per invocation: a response lands only when slug, view, range
    // and epoch all still match, so a poll started before a range change or
    // a late page from another app can never repaint the panel.
    const key: DataKey = { slug, view, range, epoch: myEpoch };
    const begin = (id: ResourceId, background: boolean): void => {
      fetchReg.set(startFetch(fetchReg(), id, key, background).registry);
    };
    // Write-through only when this invocation is still the resource's
    // current key. Success always repaints; failure repaints only a loud
    // (first) load — a quiet failure keeps the last value and only flips
    // the fetch state to `stale`.
    const land = (id: ResourceId, ok: boolean, write: () => void, message?: string): void => {
      const reg = fetchReg();
      const current = reg.keys[id] ?? null;
      if (current === null || !sameKey(current, key)) {
        return;
      }
      if (ok || !quiet) {
        write();
      }
      fetchReg.set(settleFetch(reg, id, key, ok, message ?? "fetch failed", Date.now()));
    };
    const urls = appUrls(slug, range);
    // Loud loads render the cached panels at once (no skeleton) and
    // revalidate underneath; quiet polls never touch the panels.
    const hits = quiet ? new Set<ResourceId>() : primeViewPanels(slug, view, range, force);
    const jobs: Array<Promise<void>> = [];
    if (loadersFor(view).includes("metrics")) {
      begin("metrics", quiet || hits.has("metrics"));
      jobs.push(
        api<MetricsSummary>(urls.metrics)
          .then((summary) => {
            land("metrics", true, () => {
              swr.set(urls.metrics, summary);
              metrics.set({ kind: "ready", value: { hours: range, summary } });
            });
          })
          .catch((err: unknown) => {
            land(
              "metrics",
              false,
              () => metrics.set({ kind: "error", message: String(err) }),
              String(err),
            );
          }),
      );
    }
    if (loadersFor(view).includes("actions")) {
      begin("actions", quiet || hits.has("actions"));
      jobs.push(
        loadActionsPage(slug, null)
          .then((page) => {
            land("actions", true, () => {
              // First pages only: appended pages stay out of the cache so
              // a revisit revalidates the same first page it primed.
              swr.set(urls.actions, page);
              const latest = actions();
              if (quiet && latest.kind === "ready" && latest.state.actions.length > 0) {
                // The user may have paged deeper: prepend the fresh rows
                // instead of resetting the list mid-scroll (loading and
                // error flags of the in-flight page survive the poll).
                const merged = mergeActionsPoll(latest.state, page);
                actions.set({
                  kind: "ready",
                  state: { ...latest.state, actions: merged.actions, next: merged.next },
                });
                return;
              }
              actions.set({
                kind: "ready",
                state: {
                  actions: page.actions,
                  next: page.next,
                  loadingMore: false,
                  moreError: null,
                },
              });
            });
          })
          .catch((err: unknown) => {
            land(
              "actions",
              false,
              () => actions.set({ kind: "error", message: String(err) }),
              String(err),
            );
          }),
      );
    }
    // The open-errors badge on Overview needs live counts, so the quiet
    // poll refreshes errors on the views that show it — and only those.
    const showErrors = loadersFor(view).includes("errors");
    const pollErrors = quiet && (view === "errors" || view === "overview");
    if (showErrors || pollErrors) {
      begin("errors", quiet || hits.has("errors"));
      jobs.push(
        api<ErrorsSummary>(urls.errors)
          .then((summary) => {
            land("errors", true, () => {
              swr.set(urls.errors, summary);
              errors.set({ kind: "ready", value: summary });
            });
          })
          .catch((err: unknown) => {
            land(
              "errors",
              false,
              () => errors.set({ kind: "error", message: String(err) }),
              String(err),
            );
          }),
      );
    }
    if (loadersFor(view).includes("logs")) {
      begin("logs", quiet || hits.has("logs"));
      jobs.push(
        api<{ lines: LogLine[] }>(urls.logs)
          .then((data) => {
            land("logs", true, () => {
              swr.set(urls.logs, data.lines);
              logs.set({ kind: "ready", value: data.lines });
            });
          })
          .catch((err: unknown) => {
            land(
              "logs",
              false,
              () => logs.set({ kind: "error", message: String(err) }),
              String(err),
            );
          }),
      );
    }
    if (loadersFor(view).includes("secrets")) {
      begin("secrets", quiet || hits.has("secrets"));
      jobs.push(
        secretsActions.listSecrets
          .run({ slug })
          .then((summary) => {
            land("secrets", true, () => {
              swr.set(urls.secrets, summary);
              secrets.set({ kind: "ready", value: summary });
            });
          })
          .catch((err: unknown) => {
            land(
              "secrets",
              false,
              () => secrets.set({ kind: "error", message: String(err) }),
              String(err),
            );
          }),
      );
    }
    if (loadersFor(view).includes("collaborators")) {
      begin("collaborators", quiet || hits.has("collaborators"));
      jobs.push(
        api<CollaboratorsSummary>(urls.collaborators)
          .then((summary) => {
            land("collaborators", true, () => {
              swr.set(urls.collaborators, summary);
              collaborators.set({ kind: "ready", value: summary });
            });
          })
          .catch((err: unknown) => {
            land(
              "collaborators",
              false,
              () => collaborators.set({ kind: "error", message: String(err) }),
              String(err),
            );
          }),
      );
    }
    if (loadersFor(view).includes("domains")) {
      begin("domains", quiet || hits.has("domains"));
      jobs.push(
        domainActions.listDomains
          .run({ app: slug })
          .then((summary) => {
            land("domains", true, () => {
              const merged = preserveDomainInstructions(domains(), summary);
              swr.set(urls.domains, merged);
              domains.set({ kind: "ready", value: merged });
            });
          })
          .catch((err: unknown) => {
            land(
              "domains",
              false,
              () => domains.set({ kind: "error", message: String(err) }),
              String(err),
            );
          }),
      );
    }
    await Promise.all(jobs);
  }

  function isAccountView(view: ViewId): boolean {
    return (
      view === "account" || view === "admin" || view === "admin-users" || view === "admin-apps"
    );
  }

  async function loadAccountView(r: Route, myEpoch: number, force = false): Promise<void> {
    const fresh = () => epoch === myEpoch;
    // Loud loads render the cached panels at once (no skeletons) and
    // revalidate underneath. Forced (post-write) loads take the skeleton
    // path; successes always refresh the cache.
    const prime = <T,>(url: string, set: (panel: Panel<T>) => void): void => {
      const hit = force ? null : swr.get<T>(url);
      set(hit !== null ? { kind: "ready", value: hit } : { kind: "loading" });
    };
    if (r.view === "admin") {
      const queueUrl = "/api/console/admin/moderation/queue";
      const statsUrl = "/api/console/admin/stats";
      const telemetryUrl = "/api/console/admin/telemetry";
      prime<ModerationQueue>(queueUrl, (p) => moderationQueue.set(p));
      prime<AdminStats>(statsUrl, (p) => adminStats.set(p));
      prime<TelemetrySummary>(telemetryUrl, (p) => telemetry.set(p));
      // Each panel stands alone: a failing endpoint must not wipe the
      // others.
      const [queue, stats, calls] = await Promise.allSettled([
        api<ModerationQueue>(queueUrl),
        api<AdminStats>(statsUrl),
        fetchTelemetry(),
      ]);
      if (fresh()) {
        const settle = <T,>(
          res: PromiseSettledResult<T>,
          url: string,
          set: (panel: Panel<T>) => void,
        ): void => {
          if (res.status === "fulfilled") {
            swr.set(url, res.value);
            set({ kind: "ready", value: res.value });
          } else {
            set({ kind: "error", message: String(res.reason) });
          }
        };
        settle(queue, queueUrl, (p) => moderationQueue.set(p));
        settle(stats, statsUrl, (p) => adminStats.set(p));
        settle(calls, telemetryUrl, (p) => telemetry.set(p));
        setTitle(route(), null);
      }
      return;
    }
    if (r.acctab === "connections") {
      const connsUrl = "/api/console/connections";
      const keysUrl = "/api/console/api-keys";
      prime<ConnectionsSummary>(connsUrl, (p) => connections.set(p));
      prime<ApiKeysSummary>(keysUrl, (p) => apiKeys.set(p));
      try {
        const [conns, keys] = await Promise.all([
          api<ConnectionsSummary>(connsUrl),
          api<ApiKeysSummary>(keysUrl),
        ]);
        if (fresh()) {
          swr.set(connsUrl, conns);
          swr.set(keysUrl, keys);
          connections.set({ kind: "ready", value: conns });
          apiKeys.set({ kind: "ready", value: keys });
          setTitle(route(), null);
        }
      } catch (err: unknown) {
        if (fresh()) {
          const message = String(err);
          connections.set({ kind: "error", message });
          apiKeys.set({ kind: "error", message });
        }
      }
      return;
    }
    // The Account and Usage tabs share the summary endpoint.
    const accountUrl = "/api/console/account";
    prime<AccountSummary>(accountUrl, (p) => accountSummary.set(p));
    try {
      const summary = await api<AccountSummary>(accountUrl);
      if (fresh()) {
        swr.set(accountUrl, summary);
        accountSummary.set({ kind: "ready", value: summary });
        setTitle(route(), null);
      }
    } catch (err: unknown) {
      if (fresh()) {
        accountSummary.set({ kind: "error", message: String(err) });
      }
    }
  }

  async function enter(r: Route, myEpoch: number, force = false): Promise<void> {
    scrollRailActive();
    if (isAccountView(r.view)) {
      setTitle(r, null);
      await loadAccountView(r, myEpoch, force);
      if (!r.app) {
        return;
      }
      // Fall through: keep the app detail (and the sidebar) live too.
    } else if (!r.app) {
      return;
    }
    const fresh = () => epoch === myEpoch;
    const urls = appUrls(r.app, r.range);
    // A visited app renders its cached detail and panels at once (no
    // skeletons) while the fresh responses revalidate underneath.
    const detailHit = force ? null : swr.get<AppDetail>(urls.detail);
    if (detailHit !== null) {
      detail.set({ kind: "ready", value: detailHit });
    } else {
      detail.set({ kind: "loading" });
    }
    primeViewPanels(r.app, r.view, r.range, force);
    try {
      const app = await api<AppDetail>(`/api/console/apps/${encodeURIComponent(r.app)}`);
      if (!fresh()) {
        return;
      }
      swr.set(urls.detail, app);
      detail.set({ kind: "ready", value: app });
      setTitle(r, app);
      await loadViewData(r.app, r.view, r.range, myEpoch, false, force);
    } catch (err: unknown) {
      if (fresh()) {
        const message = String(err);
        detail.set({ kind: "error", message });
        setTitle(r, null);
      }
    }
  }

  function navigate(next: Partial<Route>, replace = false): void {
    const prev = route();
    // Agents and old callers may still navigate by legacy top-level
    // account view (`usage`, …): mergeRoute lands them on the matching
    // hub tab, and anchors share the same merge through hrefFor.
    const r = mergeRoute(prev, next);
    const url = routeUrl(r);
    if (replace) {
      window.history.replaceState(null, "", url);
    } else {
      window.history.pushState(null, "", url);
    }
    route.set(r);
    const current = shellUi();
    shellUi.set({ ...current, drawer: false, openMenu: null, paletteOpen: false });
    scrollRailActive();
    epoch += 1;
    if (r.app !== prev.app) {
      void enter(r, epoch);
      return;
    }
    if (isAccountView(r.view)) {
      setTitle(r, null);
      void loadAccountView(r, epoch);
      return;
    }
    if (r.app) {
      void loadViewData(r.app, r.view, r.range, epoch, false);
    }
    const d = detail();
    if (d.kind === "ready") {
      setTitle(r, d.value);
    }
  }

  function loadMoreActions(): void {
    const current = actions();
    const r = route();
    if (current.kind !== "ready" || !current.state.next || !r.app) {
      return;
    }
    const slug = r.app;
    // The page belongs to this exact view state: navigations, range
    // changes and polls start a new actions load whose key replaces any
    // recorded one, so a late page for another app can never append here.
    const key: DataKey = { slug, view: r.view, range: r.range, epoch };
    const before = current.state.next;
    actions.set({
      kind: "ready",
      state: { ...current.state, loadingMore: true, moreError: null },
    });
    loadActionsPage(slug, before)
      .then((page) => {
        // Drop the page when the shell moved on (other app, view, range,
        // or epoch): the actions panel now belongs to a different key.
        const live = route();
        const liveKey: DataKey = {
          slug: live.app ?? "",
          view: live.view,
          range: live.range,
          epoch,
        };
        if (!sameKey(liveKey, key)) {
          return;
        }
        const latest = actions();
        if (latest.kind !== "ready") {
          return;
        }
        actions.set({
          kind: "ready",
          state: {
            actions: [...latest.state.actions, ...page.actions],
            next: page.next,
            loadingMore: false,
            moreError: null,
          },
        });
      })
      .catch((err: unknown) => {
        const live = route();
        const liveKey: DataKey = {
          slug: live.app ?? "",
          view: live.view,
          range: live.range,
          epoch,
        };
        if (!sameKey(liveKey, key)) {
          return;
        }
        const latest = actions();
        if (latest.kind !== "ready") {
          return;
        }
        actions.set({
          kind: "ready",
          state: { ...latest.state, loadingMore: false, moreError: String(err) },
        });
      });
  }

  // patchUi lives above `watch.once`: the watcher's first pass runs
  // while the boot skeleton early-returns below, and its keydown listener
  // closes over this scope — a later definition would stay unassigned.
  const patchUi = (patch: Partial<Ui>) => {
    if (patch.collapsed !== undefined && typeof window !== "undefined") {
      window.localStorage.setItem(COLLAPSED_KEY, patch.collapsed ? "1" : "0");
    }
    shellUi.set({ ...shellUi(), ...patch });
  };
  // Single-open menu helpers (component scope so the rail triggers can use
  // them; the document listeners that call them install in `watch.once`).
  const closeMenus = (returnFocus: boolean): void => {
    const current = shellUi();
    if (current.openMenu === null) {
      return;
    }
    const trigger =
      returnFocus && typeof document !== "undefined"
        ? document.getElementById(`console-${current.openMenu}-trigger`)
        : null;
    shellUi.set({ ...current, openMenu: null });
    trigger?.focus();
  };
  const openPalette = (open: boolean): void => {
    // Single-open across popover kinds: the palette closes rail menus and
    // details-popovers; details-popovers announce back (see below).
    if (open && typeof document !== "undefined") {
      closeDetailsPopovers();
    }
    patchUi({ paletteOpen: open, ...(open ? { openMenu: null } : {}) });
  };

  // Phones show the app picker as a horizontal snap row: keep the
  // current app's tile in view after boot and every navigation.
  function scrollRailActive(): void {
    if (typeof window === "undefined") {
      return;
    }
    window.requestAnimationFrame(() => {
      document
        .querySelector(`.${x(shell.railApps)} .${x(shell.tileActive)}`)
        ?.scrollIntoView({ block: "nearest", inline: "center" });
    });
  }

  // Theme: `<html data-theme>` ("outer" | "outer-dark") is the single
  // source of truth. The shells render "outer" (light, no flash) and
  // their pre-paint snippet syncs it to the OS/explicit mode before
  // first paint. Here: follow later OS changes while the attribute is
  // one this session synced itself; an externally set "outer-dark"
  // (verification tooling forces it) is honored and never overwritten.
  // The island mounts with the pre-paint classes already correct, so the
  // first sync below is idempotent.
  let ownedTheme = true;
  let lastThemeSync: string | null = null;
  function syncThemeFromAttr(): void {
    const root = document.documentElement;
    const attr = root.getAttribute("data-theme");
    const mode: ConsoleMode =
      attr === "outer-dark" ? "dark" : attr === "outer" ? "light" : resolveMode();
    lastThemeSync = attr;
    applyMode(mode);
  }

  watch.once(() => {
    if (typeof window === "undefined") {
      return;
    }
    syncThemeFromAttr();
    const mq = window.matchMedia("(prefers-color-scheme: dark)");
    mq.addEventListener("change", (e: MediaQueryListEvent) => {
      if (!ownedTheme) {
        return;
      }
      const next = e.matches ? "outer-dark" : "outer";
      lastThemeSync = next;
      document.documentElement.setAttribute("data-theme", next);
    });
    new MutationObserver(() => {
      const attr = document.documentElement.getAttribute("data-theme");
      if (attr === lastThemeSync) {
        return;
      }
      // External write (verification tooling forcing "outer-dark"): take
      // it and stop driving the attribute from the OS.
      ownedTheme = false;
      lastThemeSync = attr;
      applyMode(attr === "outer-dark" ? "dark" : "light");
    }).observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["data-theme"],
    });
    // The island prerenders at build time (no window): re-sync the route
    // from the live URL on client boot, never trusting the restored atom.
    route.set(readRoute());
    api<{ apps: ConsoleApp[] }>("/api/console/apps")
      .then(async (data) => {
        apps.set({ kind: "ready", value: data.apps });
        try {
          const me = await api<{ email: string; plan?: string; is_admin?: boolean }>(
            "/api/console/me",
          );
          email.set(me.email);
          plan.set(me.plan ?? "free");
          planKnown.set(true);
          isAdmin.set(me.is_admin ?? false);
          syncWebMcp(me.email || null, webmcpCtx);
        } catch {
          email.set("");
          plan.set("free");
          isAdmin.set(false);
          syncWebMcp(null, webmcpCtx);
        }
        const r = route();
        if (isAccountView(r.view)) {
          // Account views never depend on the app: a missing or foreign
          // `?app=` still shows them instead of hanging on skeletons.
          epoch += 1;
          await enter(r, epoch);
          return;
        }
        if (!r.app) {
          if (data.apps.length > 0) {
            const first = data.apps[0].slug;
            const next: Route = { ...r, app: first };
            window.history.replaceState(null, "", routeUrl(next));
            route.set(next);
            epoch += 1;
            await enter(next, epoch);
          }
          return;
        }
        if (
          !canOpenApp(
            isAdmin(),
            data.apps.map((a) => a.slug),
            r.app,
          )
        ) {
          detail.set({
            kind: "error",
            message: "request failed: 404",
          });
          return;
        }
        epoch += 1;
        await enter(r, epoch);
      })
      .catch((err: unknown) => {
        apps.set({ kind: "error", message: String(err) });
        const r = route();
        if (isAccountView(r.view)) {
          // Account views never need the app list: a failing
          // `/api/console/apps` still shows them instead of the fatal
          // error screen.
          epoch += 1;
          void enter(r, epoch);
          return;
        }
        detail.set({ kind: "error", message: String(err) });
      });
    // ⌘K + WebMCP wiring: `webmcpCtx` already carries the bridge for the
    // navigation actions and the confirm gate; here only the
    // identity-keyed registration stays (re-register on identity change,
    // abort on unload).
    syncWebMcp(email() || null, webmcpCtx);
    window.addEventListener("pagehide", () => {
      syncWebMcp(null, webmcpCtx);
    });
    // One shared dismiss contract for every shell popover: outside pointer
    // down, Escape (focus returns to the trigger), item select, and route
    // change all close; only one is ever open (see closeMenus/openPalette
    // above). The rail menus are controlled `Popover`s, so outside-press
    // and Escape (with focus return) are the parts' job; details-popovers
    // (D1 filter/sort) dismiss themselves via installPopoverDismiss and
    // announce openings so the shell menus close.
    installPopoverDismiss();
    document.addEventListener(POPOVER_OPENED_EVENT, () => {
      closeMenus(false);
    });
    window.addEventListener("keydown", (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        openPalette(!shellUi().paletteOpen);
        return;
      }
      if (e.key === "Escape") {
        const current = shellUi();
        const confirm = pendingConfirm();
        if (confirm) {
          confirm.reject(new Error(`"${confirm.action.name}" was cancelled — nothing ran.`));
        } else if (current.paletteOpen) {
          shellUi.set({ ...current, paletteOpen: false });
        } else if (current.openMenu !== null || current.drawer) {
          closeMenus(current.openMenu !== null);
          shellUi.set({ ...shellUi(), drawer: false });
        }
      }
    });
    window.addEventListener("popstate", () => {
      const r = readRoute();
      route.set(r);
      // Back/forward is a route change: every popover closes with it.
      closeDetailsPopovers();
      shellUi.set({ ...shellUi(), openMenu: null, paletteOpen: false });
      if (isAccountView(r.view)) {
        // Like boot: the account view stands alone, whatever `?app=` says.
        epoch += 1;
        void enter(r, epoch);
        return;
      }
      if (!r.app) {
        return;
      }
      const known = apps();
      if (
        known.kind === "ready" &&
        r.app &&
        !canOpenApp(
          isAdmin(),
          known.value.map((a) => a.slug),
          r.app,
        )
      ) {
        detail.set({ kind: "error", message: "request failed: 404" });
        return;
      }
      epoch += 1;
      void enter(r, epoch);
    });
    // Noite's live feed, polling edition: refresh the visible view only.
    // Account views never poll.
    window.setInterval(() => {
      const r = route();
      if (!r.app || isAccountView(r.view) || document.hidden) {
        return;
      }
      void loadViewData(r.app, r.view, r.range, epoch, true);
    }, 10_000);
  });

  const r = route();
  const appsPanel = apps();
  const detailPanel = detail();

  if (appsPanel.kind === "loading") {
    return (
      <div class={x(shell.boot)} role="status" aria-label="Loading console">
        <div class={`${skeleton()} ${x(shell.bootRail)}`} />
        <div class={`${skeleton()} ${x(shell.bootMain)}`} />
      </div>
    );
  }
  // A failing `/api/console/apps` is fatal for app views only: account
  // views (`?t=connections`, `?t=usage`, ...) stand alone on an empty rail.
  const list = appsPanel.kind === "ready" ? appsPanel.value : [];
  const accountView = isAccountView(r.view);
  if (appsPanel.kind === "error" && !accountView) {
    return (
      <div class={x(shell.center)} role="alert">
        <div class={`${alert({ variant: "destructive" })} ${x(ui.minW0)}`}>
          <span class={x(ui.minW0)}>Couldn't load your apps: {appsPanel.message}</span>
        </div>
        <a class={button({ variant: "secondary" })} href="/console/sign-in">
          Sign in
        </a>
      </div>
    );
  }

  // admin-all-apps branch: a pure admin owns no apps, so the rail is empty;
  // when they open an app from the directory, the loaded detail (not the
  // rail) decides — otherwise every foreign app renders "No apps yet".
  if (list.length === 0 && !accountView && detailPanel.kind !== "ready") {
    return (
      <div class={x(shell.center)} role="status">
        <img src="/logo.svg" alt="Outer home" width={28} height={28} />
        <h1 class={x(ui.textXl, ui.fontSemibold, ui.m0)}>No apps yet</h1>
        <p class={x(ui.m0, ui.textSm, ui.mutedText)}>
          Apps are created by your agent. In Claude or ChatGPT, add Outer from the{" "}
          <a
            class={x(shell.link)}
            href="https://claude.ai/directory/outer"
            target="_blank"
            rel="noopener noreferrer"
          >
            Claude directory
          </a>{" "}
          or{" "}
          <a
            class={x(shell.link)}
            href="https://chatgpt.com/plugins/plugin_asdk_app_6b07f73957d88191ae53334a3762407f"
            target="_blank"
            rel="noopener noreferrer"
          >
            ChatGPT plugins
          </a>
          ; other agents connect over MCP at{" "}
          <code class={x(shell.code)}>https://outer.now/mcp</code>. There is nothing to click here
          yet.
        </p>
      </div>
    );
  }
  function reloadAccount(): void {
    epoch += 1;
    void loadAccountView(route(), epoch);
  }
  const hubPanel =
    r.acctab === "connections" ? (
      <ConnectionsView
        connections={connections()}
        keys={apiKeys()}
        onReload={reloadAccount}
        onRetry={reloadAccount}
      />
    ) : r.acctab === "usage" ? (
      <UsageView
        key={r.upgrade ? "usage-upgrade" : "usage"}
        panel={accountSummary()}
        onRetry={reloadAccount}
        startOpen={r.upgrade}
        onUpgradeClose={() => {
          if (route().upgrade) {
            navigate({ upgrade: false }, true);
          }
        }}
      />
    ) : (
      <AccountView panel={accountSummary()} onRetry={reloadAccount} />
    );
  const adminPanel = (
    <AdminView
      queue={moderationQueue()}
      stats={adminStats()}
      telemetry={telemetry()}
      isAdmin={isAdmin()}
      onRetry={reloadAccount}
      onMutated={reloadFresh}
      onOpenCode={(slug, sha) => navigate({ app: slug, view: "code", sha })}
    />
  );
  // admin-users branch: its own destination in ADMIN_VIEWS, next to Admin.
  // The card fetches its own pages, so the shell has nothing to load;
  // non-admins get the same Admins-only note as the Admin page (the
  // server 404s their reads anyway).
  const usersPanel = isAdmin() ? (
    <AdminUsersCard />
  ) : (
    <div class={x(ui.flexCol, ui.gap3, ui.minW0)}>
      <div class={`${alert()} ${x(ui.minW0)}`} role="alert">
        <span class={x(ui.minW0)}>Admins only — this page lists every account.</span>
      </div>
    </div>
  );
  // admin-apps branch: the all-apps directory, moved out of the Admin
  // overview into its own destination. Same shape as the users branch:
  // the card fetches its own pages; non-admins get the Admins-only note.
  const adminAppsPanel = isAdmin() ? (
    <AdminAllAppsCard onOpenApp={(slug) => navigate({ app: slug, view: "overview" })} />
  ) : (
    <div class={x(ui.flexCol, ui.gap3, ui.minW0)}>
      <div class={`${alert()} ${x(ui.minW0)}`} role="alert">
        <span class={x(ui.minW0)}>Admins only — this page lists every app.</span>
      </div>
    </div>
  );
  const accountPanel = accountView
    ? r.view === "admin"
      ? adminPanel
      : r.view === "admin-users"
        ? usersPanel
        : r.view === "admin-apps"
          ? adminAppsPanel
          : hubPanel
    : null;
  const active =
    list.find((a) => a.slug === r.app) ?? (detailPanel.kind === "ready" ? detailPanel.value : null);
  const errorsPanel = errors();
  const openErrors =
    errorsPanel.kind === "ready"
      ? errorsPanel.value.issues.filter((i) => i.status === "open").length
      : 0;
  // Sidebar Upgrade button: only on a known free plan (never while `/me`
  // is loading, never for pro). It links to Usage & plan with the upgrade
  // modal opened; the same aside renders in the mobile drawer.
  const showUpgrade = planKnown() && plan() === "free";

  // (patchUi moved above `watch.once`; see the note there.)

  // Reload the visible view's data (error Retry buttons reuse it).
  function reload(): void {
    const current = route();
    if (current.app && !isAccountView(current.view)) {
      void loadViewData(current.app, current.view, current.range, epoch, false);
    } else if (isAccountView(current.view)) {
      epoch += 1;
      void loadAccountView(current, epoch);
    }
  }

  // Reload the visible view's data from the server, skipping the SWR
  // cache: post-write refreshes (secrets, deploys) show skeletons, then
  // fresh responses that also refresh the cache.
  function reloadFresh(): void {
    const current = route();
    if (current.app && !isAccountView(current.view)) {
      void loadViewData(current.app, current.view, current.range, epoch, false, true);
    } else if (isAccountView(current.view)) {
      epoch += 1;
      void loadAccountView(current, epoch, true);
    }
  }

  // rollback changes what the detail carries, and delete changes the rail.
  function refreshDetail(): void {
    const r = route();
    if (r.app && !isAccountView(r.view)) {
      epoch += 1;
      void enter(r, epoch, true);
    }
  }

  async function reloadApps(): Promise<ConsoleApp[]> {
    try {
      const data = await api<{ apps: ConsoleApp[] }>("/api/console/apps");
      apps.set({ kind: "ready", value: data.apps });
      return data.apps;
    } catch {
      return [];
    }
  }

  // After a delete: refresh the rail, then move to the next app (or clear
  // the app, which renders the no-apps state).
  function afterDelete(): void {
    const gone = route().app;
    if (gone) {
      swr.invalidatePrefix(`/api/console/apps/${encodeURIComponent(gone)}`);
    }
    void reloadApps().then((list) => {
      const next = list.find((a) => a.slug !== gone) ?? null;
      navigate({ app: next?.slug ?? null, view: "overview" });
    });
  }
  if (pendingConfirm() && typeof window !== "undefined") {
    // Move focus into the confirm dialog when it opens (Escape and the
    // backdrop both cancel; only steal focus when it is elsewhere).
    window.requestAnimationFrame(() => {
      const modal = document.querySelector("[data-confirm-modal]");
      if (modal && !modal.contains(document.activeElement)) {
        modal.querySelector<HTMLElement>("[data-confirm-ok]")?.focus();
      }
    });
  }

  return (
    <div class={x(shell.app)}>
      <a class="skip-link" href="#console-main">
        Skip to content
      </a>
      <nav class={x(shell.rail)} aria-label="Applications">
        <a
          class={x(shell.tile)}
          data-tip="Outer console"
          href={list.length > 0 ? hrefFor(r, { app: list[0].slug, view: "overview" }) : "/console"}
          aria-label="Outer console"
          onclick={(e: Event) => {
            if (list.length > 0) {
              linkTo(e, () => navigate({ app: list[0].slug, view: "overview" }));
            }
          }}
        >
          <img src="/logo.svg" alt="" width={22} height={22} />
        </a>
        <div class={x(shell.railApps)} role="list">
          {list.map((a) => (
            <a
              key={a.slug}
              role="listitem"
              href={hrefFor(r, { app: a.slug, view: "overview" })}
              class={x(shell.tile, a.slug === r.app && shell.tileActive)}
              data-tip={appTip(a, " · ")}
              title={appTip(a, " · ")}
              aria-label={
                a.role === "collaborator"
                  ? `${a.slug}, ${a.status}, shared with you${a.deletes_at != null ? `, deletes ${when(a.deletes_at)}` : ""}`
                  : `${a.slug}, ${a.status}${a.deletes_at != null ? `, deletes ${when(a.deletes_at)}` : ""}`
              }
              aria-current={a.slug === r.app ? "page" : undefined}
              onclick={(e: Event) => {
                if (a.slug !== r.app) {
                  linkTo(e, () => navigate({ app: a.slug, view: "overview" }));
                } else {
                  linkTo(e, () => {});
                }
              }}
            >
              <span class={x(shell.dot, dotTone(a.status))} aria-hidden="true" />
              <span class={avatar()} aria-hidden="true">
                <span class={avatarFallback()}>{monogram(a.slug)}</span>
              </span>
            </a>
          ))}
          {active?.admin === true && (
            <a
              key={`admin-${active.slug}`}
              href={hrefFor(r, { app: active.slug, view: "overview" })}
              role="listitem"
              class={x(shell.tile, shell.tileActive)}
              data-tip={`${active.slug} · ${active.status} · Admin view`}
              title={`${active.slug} · ${active.status} · Admin view`}
              aria-label={`${active.slug}, ${active.status}, viewing as admin`}
              aria-current="page"
              onclick={(e: Event) =>
                linkTo(e, () => navigate({ app: active.slug, view: "overview" }))
              }
            >
              <span class={x(shell.dot, dotTone(active.status))} aria-hidden="true" />
              <span class={avatar()} aria-hidden="true">
                <span class={avatarFallback()}>{monogram(active.slug)}</span>
              </span>
            </a>
          )}
        </div>
        <Popover
          open={shellUi().openMenu === "create"}
          onOpenChange={(open) => {
            if (open) {
              closeDetailsPopovers();
              patchUi({ openMenu: "create", paletteOpen: false });
            } else if (shellUi().openMenu === "create") {
              patchUi({ openMenu: null });
            }
          }}
        >
          <div data-shell-menu="create">
            <PopoverTrigger
              id="console-create-trigger"
              class={x(shell.tile)}
              data-tip="How apps are created"
              title="How apps are created"
              aria-label="How apps are created"
            >
              <PlusIcon />
            </PopoverTrigger>
            <PopoverContent
              side="right"
              align="start"
              id="console-create-menu"
              class={`${popoverContent()} ${x(shell.createPop)}`}
              role="dialog"
              aria-label="Creating apps"
            >
              <div class={x(ui.flex, ui.itemsCenter, ui.justifyBetween, ui.gap2, ui.minW0, ui.mb1)}>
                <strong class={x(ui.minW0, ui.flex1, ui.truncate, ui.textSm, ui.fontSemibold)}>
                  Apps are created by your agent
                </strong>
                <button
                  type="button"
                  class={button({ variant: "ghost", size: "iconSm" })}
                  aria-label="Close"
                  onclick={() => closeMenus(true)}
                >
                  <CloseIcon size={14} />
                </button>
              </div>
              <p class={x(ui.m0, ui.minW0, ui.textSm, ui.mutedText)}>
                There is no click-to-create here. Ask your agent to create an app. In Claude or
                ChatGPT, add Outer from the{" "}
                <a
                  class={x(shell.link)}
                  href="https://claude.ai/directory/outer"
                  target="_blank"
                  rel="noopener noreferrer"
                >
                  Claude directory
                </a>{" "}
                or{" "}
                <a
                  class={x(shell.link)}
                  href="https://chatgpt.com/plugins/plugin_asdk_app_6b07f73957d88191ae53334a3762407f"
                  target="_blank"
                  rel="noopener noreferrer"
                >
                  ChatGPT plugins
                </a>
                ; other agents connect over MCP:
              </p>
              <p class={x(ui.m0, ui.mt2, ui.flex, ui.itemsCenter, ui.gap2, ui.minW0)}>
                <code
                  class={`${x(shell.code)} ${x(ui.minW0, ui.flex1, ui.truncate)}`}
                  title="https://outer.now/mcp"
                >
                  https://outer.now/mcp
                </code>
                <CopyButton value="https://outer.now/mcp" label="Copy MCP URL" />
              </p>
              <p class={x(ui.m0, ui.mt2, ui.minW0, ui.textXs, ui.mutedText)}>
                Press <kbd class={kbd()}>Esc</kbd> to close
              </p>
            </PopoverContent>
          </div>
        </Popover>
        <button
          type="button"
          class={x(shell.tile)}
          data-tip="Search ⌘K"
          aria-label="Search (⌘K)"
          title="Search (⌘K)"
          onclick={() => openPalette(true)}
        >
          <SearchIcon />
        </button>
        <div class={x(shell.railFoot)}>
          <a
            class={x(shell.tile)}
            data-tip="Docs"
            href="/docs"
            target="_blank"
            rel="noopener noreferrer"
            aria-label="Docs (opens in a new tab)"
          >
            <DocsIcon />
          </a>
          <Popover
            open={shellUi().openMenu === "account"}
            onOpenChange={(open) => {
              if (open) {
                closeDetailsPopovers();
                patchUi({ openMenu: "account", paletteOpen: false });
              } else if (shellUi().openMenu === "account") {
                patchUi({ openMenu: null });
              }
            }}
          >
            <div data-shell-menu="account">
              <PopoverTrigger
                id="console-account-trigger"
                class={x(shell.accountBtn)}
                data-tip={email() ? `Account: ${email()}` : "Account"}
                title={email() ? `Account: ${email()}` : "Account"}
                aria-label={email() ? `Account: ${email()}` : "Account"}
              >
                <span class={avatar()} aria-hidden="true">
                  <span class={avatarFallback()}>{(email() || "?").slice(0, 1).toUpperCase()}</span>
                </span>
              </PopoverTrigger>
              <PopoverContent
                side="right"
                align="end"
                id="console-account-menu"
                class={`${popoverContent()} ${x(shell.accountPop)}`}
                role="menu"
                aria-label="Account"
              >
                <ul class={`${x(shell.navList)} ${x(ui.minW0, ui.wFull)}`}>
                  <li class={`${menuLabel()} ${x(ui.minW0)}`}>
                    <span class={x(ui.block, ui.truncate)} title={email()}>
                      {email() || "Account"}
                    </span>
                  </li>
                  <li class={x(ui.minW0)}>
                    <a
                      class={`${menuItem()} ${x(ui.plainLink)}`}
                      href={hrefFor(r, { view: "account", acctab: "account" })}
                      onclick={(e: Event) =>
                        linkTo(e, () => navigate({ view: "account", acctab: "account" }))
                      }
                    >
                      <AccountIcon size={16} />
                      <span class={x(ui.minW0, ui.flex1, ui.truncate)}>Account</span>
                    </a>
                  </li>
                  <li class={x(ui.minW0)}>
                    <a
                      class={`${menuItem()} ${x(ui.plainLink)}`}
                      href={hrefFor(r, { view: "account", acctab: "connections" })}
                      onclick={(e: Event) =>
                        linkTo(e, () => navigate({ view: "account", acctab: "connections" }))
                      }
                    >
                      <ViewIcon id="connections" />
                      <span class={x(ui.minW0, ui.flex1, ui.truncate)}>Connections & keys</span>
                    </a>
                  </li>
                  <li class={x(ui.minW0)}>
                    <a
                      class={`${menuItem()} ${x(ui.plainLink)}`}
                      href={hrefFor(r, { view: "account", acctab: "usage" })}
                      onclick={(e: Event) =>
                        linkTo(e, () => navigate({ view: "account", acctab: "usage" }))
                      }
                    >
                      <ViewIcon id="usage" />
                      <span class={x(ui.minW0, ui.flex1, ui.truncate)}>Usage & plan</span>
                    </a>
                  </li>
                  {isAdmin() && (
                    <li class={x(ui.minW0)}>
                      <a
                        class={`${menuItem()} ${x(ui.plainLink)}`}
                        href={hrefFor(r, { view: "admin" })}
                        onclick={(e: Event) => linkTo(e, () => navigate({ view: "admin" }))}
                      >
                        <ShieldIcon size={16} />
                        <span class={x(ui.minW0, ui.flex1, ui.truncate)}>Admin</span>
                      </a>
                    </li>
                  )}
                  <li class={x(ui.minW0)}>
                    <button
                      type="button"
                      class={`${menuItem()} ${x(ui.wFull)}`}
                      onclick={() => {
                        // Never share cached reads with the next sign-in.
                        swr.clear();
                        void fetch("/api/console/sign-out", {
                          method: "POST",
                        }).finally(() => {
                          window.location.assign("/console/sign-in");
                        });
                      }}
                    >
                      <SignOutIcon size={16} />
                      <span class={x(ui.minW0, ui.flex1, ui.truncate)}>Sign out</span>
                    </button>
                  </li>
                </ul>
              </PopoverContent>
            </div>
          </Popover>
        </div>
      </nav>

      {active && !accountView && (
        <div class={x(shell.drawer)}>
          {shellUi().drawer && (
            <button
              type="button"
              class={x(shell.scrim)}
              aria-label="Close navigation"
              onclick={() => patchUi({ drawer: false })}
            />
          )}
          <aside
            class={x(
              shell.side,
              shellUi().collapsed && shell.sideDesktopHidden,
              shellUi().drawer && shell.sideMobileOpen,
            )}
            aria-label="App navigation"
          >
            <div class={x(shell.sideHead)}>
              <div class={x(ui.minW0, ui.flex1)}>
                <p
                  class={x(ui.m0, ui.minW0, ui.breakWords, ui.textBase, ui.fontSemibold)}
                  title={active.slug}
                >
                  {active.slug}
                </p>
                <div class={x(ui.flex, ui.flexWrap, ui.itemsCenter, ui.gap15, ui.minW0, ui.mt2)}>
                  <span
                    class={`${badge({ variant: "outline" })} ${x(statusTone(active.status), ui.textXs)}`}
                    title={active.status}
                  >
                    {active.status}
                  </span>
                  {active.role === "collaborator" && (
                    <span
                      class={`${badge({ variant: "outline" })} ${x(ui.infoText, ui.textXs)}`}
                      title="Shared with you — you can change this app, but only the owner manages it"
                    >
                      Shared
                    </span>
                  )}
                  {active.admin === true && (
                    <span
                      class={`${badge({ variant: "outline" })} ${x(ui.warningText, ui.textXs)}`}
                      title="Viewing as admin — every read and mutation is audited"
                    >
                      Admin view
                    </span>
                  )}
                </div>
              </div>
              <span class={x(shell.onlyDesktop)}>
                <button
                  type="button"
                  class={button({ variant: "ghost", size: "iconSm" })}
                  title="Collapse sidebar"
                  aria-label="Collapse sidebar"
                  onclick={() => patchUi({ collapsed: true })}
                >
                  <CollapseIcon />
                </button>
              </span>
            </div>
            <ul class={`${x(shell.navList)} ${x(ui.wFull, ui.minW0)}`}>
              <li class={`${menuLabel()} ${x(ui.minW0)}`}>App</li>
              {VIEWS.filter((v) => v.id !== "d1").map((v) => (
                <li key={v.id} class={x(ui.minW0)}>
                  <a
                    href={hrefFor(r, { view: v.id as ViewId, codeTab: null })}
                    class={`${menuItem({ highlighted: r.view === v.id })} ${x(ui.minW0, ui.plainLink)}`}
                    aria-current={r.view === v.id ? "page" : undefined}
                    onclick={(e: Event) =>
                      linkTo(e, () => navigate({ view: v.id as ViewId, codeTab: null }))
                    }
                  >
                    <ViewIcon id={v.id as ViewId} />
                    <span class={x(ui.minW0, ui.flex1, ui.truncate)}>{v.label}</span>
                    {v.id === "errors" && openErrors > 0 && (
                      <span
                        class={`${badge({ variant: "secondary" })} ${x(ui.textXs, ui.mlAuto, ui.shrink0)}`}
                        title={`${openErrors} open errors`}
                        aria-label={`${openErrors} open errors`}
                      >
                        {openErrors}
                      </span>
                    )}
                  </a>
                </li>
              ))}
              <li class={`${menuLabel()} ${x(ui.minW0)}`}>Data</li>
              {/* R2, Durable Objects and D1 are owner-only in v1 (every endpoint 403s for collaborators). */}
              {active.role === "owner" && (
                <>
                  <D1Nav
                    active={r.view === "d1"}
                    href={hrefFor(r, { view: "d1" })}
                    setRoute={(next) => navigate(next)}
                  />
                  {DATA_VIEWS.map((v) => (
                    <li key={v.id} class={x(ui.minW0)}>
                      <a
                        href={hrefFor(r, { view: v.id })}
                        class={`${menuItem({ highlighted: r.view === v.id })} ${x(ui.minW0, ui.plainLink)}`}
                        aria-current={r.view === v.id ? "page" : undefined}
                        onclick={(e: Event) => linkTo(e, () => navigate({ view: v.id }))}
                      >
                        <DatabaseIcon />
                        <span class={x(ui.minW0, ui.flex1, ui.truncate)}>{v.label}</span>
                      </a>
                    </li>
                  ))}
                </>
              )}
            </ul>
            <div class={x(shell.sideFoot)}>
              {showUpgrade && (
                <a
                  class={`${button({ size: "sm" })} ${x(ui.wFull, ui.mb1)}`}
                  href={hrefFor(r, { view: "account", acctab: "usage", upgrade: true })}
                  onclick={(e: Event) =>
                    linkTo(e, () => navigate({ view: "account", acctab: "usage", upgrade: true }))
                  }
                >
                  Upgrade to Pro
                </a>
              )}
              <p
                class={x(ui.m0, ui.minW0, ui.truncate, ui.fontMono, ui.textXs, ui.mutedText)}
                title={active.url}
              >
                {active.url}
              </p>
              <div class={x(ui.flex, ui.itemsCenter, ui.gap2, ui.minW0, ui.mt2)}>
                <CopyButton value={active.url} label="Copy app URL" />
                <a
                  class={`${x(shell.link)} ${x(ui.minW0, ui.flex1, ui.truncate)}`}
                  href={active.url}
                  title={active.url}
                >
                  Open app
                </a>
              </div>
            </div>
          </aside>
          <div class={x(shell.content)}>
            <main class={x(shell.main)} id="console-main" tabindex={-1}>
              <div class={x(shell.mainHead)}>
                {shellUi().collapsed && (
                  <span class={x(shell.onlyDesktop)}>
                    <button
                      type="button"
                      class={button({ variant: "ghost", size: "iconSm" })}
                      title="Expand sidebar"
                      aria-label="Expand sidebar"
                      onclick={() => patchUi({ collapsed: false })}
                    >
                      <ExpandIcon />
                    </button>
                  </span>
                )}
                <span class={x(shell.onlyMobile)}>
                  <button
                    type="button"
                    class={button({ variant: "ghost", size: "iconSm" })}
                    title="Open navigation"
                    aria-label="Open navigation"
                    onclick={() => patchUi({ drawer: true })}
                  >
                    <MenuIcon />
                  </button>
                </span>
                <h1
                  class={x(ui.textXl, ui.fontSemibold, ui.m0, ui.minW0, ui.flex1, ui.truncate)}
                  title={VIEW_TITLES[r.view]}
                >
                  {VIEW_TITLES[r.view]}
                </h1>
                {(r.view === "overview" || r.view === "metrics") && (
                  <div
                    class={`${segmentedControl()} ${x(ui.mlAuto, ui.shrink0)}`}
                    role="group"
                    aria-label="Metrics range"
                  >
                    {RANGES.map((opt) => (
                      <a
                        key={opt.hours}
                        href={hrefFor(r, { range: opt.hours })}
                        class={`${segmentedControlItem({ checked: r.range === opt.hours })} ${x(ui.plainLink)}`}
                        title={opt.title}
                        aria-pressed={ariaState(r.range === opt.hours)}
                        onclick={(e: Event) => linkTo(e, () => navigate({ range: opt.hours }))}
                      >
                        {opt.label}
                      </a>
                    ))}
                  </div>
                )}
              </div>
              {staleMessage(fetchReg(), loadersFor(r.view)) !== null && (
                <div class={`${alert()} ${x(ui.minW0)}`} role="status">
                  <span class={x(ui.minW0)}>Couldn't refresh — retrying</span>
                </div>
              )}
              <div class={x(shell.onlyMobileBlock)}>
                <nav class={`${tabsList()} ${x(ui.wFull, ui.minW0)}`} aria-label="Views">
                  {VIEWS.filter((v) => v.id !== "d1").map((v) => (
                    <a
                      key={v.id}
                      href={hrefFor(r, { view: v.id as ViewId, codeTab: null })}
                      aria-current={r.view === v.id ? "page" : undefined}
                      class={`${tabsTab({ selected: r.view === v.id })} ${x(ui.plainLink)}`}
                      onclick={(e: Event) =>
                        linkTo(e, () => navigate({ view: v.id as ViewId, codeTab: null }))
                      }
                    >
                      {v.label}
                    </a>
                  ))}
                </nav>
              </div>
              <div class={x(ui.flexCol, ui.gap3, ui.minW0)}>
                {!accountView && detailPanel.kind === "loading" && (
                  <>
                    <div
                      class={`${skeleton()} ${x(shell.bootMain, ui.wFull)}`}
                      role="status"
                      aria-label="Loading app"
                    />
                    <div class={`${skeleton()} ${x(shell.bootMain, ui.wFull)}`} />
                    <div class={`${skeleton()} ${x(shell.bootRail, ui.wFull)}`} />
                  </>
                )}
                {!accountView &&
                  detailPanel.kind === "error" &&
                  (isAdmin() && r.view === "code" && r.app ? (
                    <>
                      <div class={`${alert()} ${x(ui.minW0)}`} role="note">
                        <span class={x(ui.minW0)}>
                          Inspecting{" "}
                          <strong class={x(ui.truncate)} title={r.app}>
                            {r.app}
                          </strong>{" "}
                          as admin (read-only — every read is audited).
                        </span>
                      </div>
                      <CodeView
                        key={r.sha ?? "live"}
                        slug={r.app}
                        deploys={[]}
                        initialSha={r.sha}
                        initialTab={r.codeTab ?? "files"}
                        onPickSha={(sha) => navigate({ sha }, true)}
                        onSwitchTab={(codeTab) => navigate({ codeTab }, true)}
                        admin
                      />
                    </>
                  ) : (
                    <div
                      class={`${alert({ variant: "destructive" })} ${x(ui.flexCol, ui.gap3, ui.minW0)}`}
                      role="alert"
                    >
                      <span class={x(ui.minW0)}>
                        Couldn't load this app (unknown or not yours).
                      </span>
                      {list.length > 0 ? (
                        <a
                          class={`${button({ size: "sm" })} ${x(ui.minW0, ui.shrink0)}`}
                          href={hrefFor(r, { app: list[0].slug, view: "overview" })}
                          onclick={(e: Event) =>
                            linkTo(e, () => navigate({ app: list[0].slug, view: "overview" }))
                          }
                        >
                          <span class={x(ui.truncate)} title={`Back to ${list[0].slug}`}>
                            Back to {list[0].slug}
                          </span>
                        </a>
                      ) : (
                        <a
                          class={`${button({ size: "sm" })} ${x(ui.minW0, ui.shrink0)}`}
                          href={hrefFor(
                            r,
                            isAdmin()
                              ? { app: null, view: "admin" }
                              : { app: null, view: "account", acctab: "account" },
                          )}
                          onclick={(e: Event) =>
                            linkTo(e, () =>
                              navigate(
                                isAdmin()
                                  ? { app: null, view: "admin" }
                                  : { app: null, view: "account", acctab: "account" },
                              ),
                            )
                          }
                        >
                          <span
                            class={x(ui.truncate)}
                            title={isAdmin() ? "Back to Admin" : "Back to Account"}
                          >
                            {isAdmin() ? "Back to Admin" : "Back to Account"}
                          </span>
                        </a>
                      )}
                    </div>
                  ))}
                {!accountView && detailPanel.kind === "ready" && (
                  <>
                    {detailPanel.value.admin === true && (
                      <div class={`${alert()} ${x(ui.minW0, ui.mb3)}`} role="note">
                        <span class={x(ui.minW0)}>
                          Admin view of{" "}
                          <strong class={x(ui.truncate)} title={detailPanel.value.slug}>
                            {detailPanel.value.slug}
                          </strong>{" "}
                          — every read and mutation is audited.
                        </span>
                      </div>
                    )}
                    <ViewBody
                      route={r}
                      onView={(view) => navigate({ view })}
                      viewHref={(view) => hrefFor(route(), { view })}
                      onRoute={(next) => navigate(next)}
                      app={detailPanel.value}
                      slug={r.app as string}
                      metrics={metrics()}
                      actions={actions()}
                      errors={errors()}
                      logs={logs()}
                      secrets={secrets()}
                      collaborators={collaborators()}
                      domains={domains()}
                      expanded={shellUi().expanded}
                      onToggleExpand={(id) => {
                        const cur = shellUi().expanded;
                        patchUi({
                          expanded: cur.includes(id) ? cur.filter((x) => x !== id) : [...cur, id],
                        });
                      }}
                      onLoadMore={loadMoreActions}
                      onPickSha={(sha) => navigate({ sha }, true)}
                      onShowChanges={(sha) => navigate({ view: "code", sha, codeTab: "changes" })}
                      onSwitchCodeTab={(codeTab) => navigate({ codeTab }, true)}
                      onRefreshLogs={() => {
                        const rr = route();
                        const slug = rr.app;
                        if (!slug) {
                          return;
                        }
                        const key: DataKey = {
                          slug,
                          view: rr.view,
                          range: rr.range,
                          epoch,
                        };
                        fetchReg.set(startFetch(fetchReg(), "logs", key, false).registry);
                        logs.set({ kind: "loading" });
                        api<{ lines: LogLine[] }>(
                          `/api/console/apps/${encodeURIComponent(slug)}/logs?limit=100`,
                        )
                          .then((data) => {
                            const reg = fetchReg();
                            const current = reg.keys.logs ?? null;
                            if (current === null || !sameKey(current, key)) {
                              return;
                            }
                            logs.set({ kind: "ready", value: data.lines });
                            swr.set(
                              `/api/console/apps/${encodeURIComponent(slug)}/logs?limit=100`,
                              data.lines,
                            );
                            fetchReg.set(
                              settleFetch(reg, "logs", key, true, undefined, Date.now()),
                            );
                          })
                          .catch((err: unknown) => {
                            const reg = fetchReg();
                            const current = reg.keys.logs ?? null;
                            if (current === null || !sameKey(current, key)) {
                              return;
                            }
                            logs.set({ kind: "error", message: String(err) });
                            fetchReg.set(settleFetch(reg, "logs", key, false, String(err)));
                          });
                      }}
                      onJumpToIssue={(fingerprint) => {
                        pendingJump.set(fingerprint);
                        navigate({ view: "errors" });
                      }}
                      jumpToIssue={pendingJump()}
                      onJumpConsumed={() => pendingJump.set(null)}
                      jumpToDeploy={r.view === "deploys" ? r.deploy : null}
                      onDeployJumpConsumed={() => navigate({ deploy: null }, true)}
                      onRetry={reload}
                      onSecretsChanged={reloadFresh}
                      onRefreshDetail={refreshDetail}
                      onDeleted={afterDelete}
                      plan={plan()}
                      onCollaboratorsChanged={() => {
                        const rr = route();
                        // Refresh the card through the same quiet path as the
                        // 10 s poll: no skeleton flash, epoch-guarded.
                        if (rr.app) {
                          void loadViewData(rr.app, "settings", rr.range, epoch, true);
                        }
                      }}
                      onAddDomain={async (hostname: string) => {
                        const slug = route().app;
                        if (!slug) {
                          return;
                        }
                        const added = await domainActions.addDomain.run({ app: slug, hostname });
                        const summary = await domainActions.listDomains.run({ app: slug });
                        // Keep the claim's DNS instructions from the add
                        // response: a plain read cannot carry the pending TXT
                        // token, and refetching alone would drop them.
                        const merged = { ...summary, domains: [added.domain] };
                        domains.set({ kind: "ready", value: merged });
                        swr.set(`/api/console/apps/${encodeURIComponent(slug)}/domains`, merged);
                      }}
                      onRefreshDomains={async () => {
                        const slug = route().app;
                        if (!slug) {
                          return;
                        }
                        const res = await domainActions.refreshDomains.run({ app: slug });
                        const summary = await domainActions.listDomains.run({ app: slug });
                        // Refresh carries the live domain; `null` means removed.
                        if (res.domain && domains().kind === "ready") {
                          const merged = { ...summary, domains: [res.domain] };
                          domains.set({ kind: "ready", value: merged });
                          swr.set(`/api/console/apps/${encodeURIComponent(slug)}/domains`, merged);
                          return;
                        }
                        domains.set({ kind: "ready", value: summary });
                        swr.set(`/api/console/apps/${encodeURIComponent(slug)}/domains`, summary);
                      }}
                      onRemoveDomain={async () => {
                        const slug = route().app;
                        if (!slug) {
                          return;
                        }
                        await domainActions.removeDomain.run({ app: slug });
                        const summary = await domainActions.listDomains.run({ app: slug });
                        domains.set({ kind: "ready", value: summary });
                        swr.set(`/api/console/apps/${encodeURIComponent(slug)}/domains`, summary);
                      }}
                    />
                  </>
                )}
              </div>
            </main>
          </div>
        </div>
      )}
      {r.view === "account" && (
        <div class={x(shell.drawer)}>
          {shellUi().drawer && (
            <button
              type="button"
              class={x(shell.scrim)}
              aria-label="Close navigation"
              onclick={() => patchUi({ drawer: false })}
            />
          )}
          <aside
            class={x(
              shell.side,
              shellUi().collapsed && shell.sideDesktopHidden,
              shellUi().drawer && shell.sideMobileOpen,
            )}
            aria-label="Account navigation"
          >
            <div class={x(shell.sideHead)}>
              <div class={x(ui.minW0, ui.flex1)}>
                <p
                  class={x(ui.m0, ui.minW0, ui.truncate, ui.textBase, ui.fontSemibold)}
                  title="Account"
                >
                  Account
                </p>
                <p class={x(ui.m0, ui.minW0, ui.truncate, ui.textXs, ui.mutedText)} title={email()}>
                  {email() || "Signed in"}
                </p>
              </div>
              <span class={x(shell.onlyDesktop)}>
                <button
                  type="button"
                  class={button({ variant: "ghost", size: "iconSm" })}
                  title="Collapse sidebar"
                  aria-label="Collapse sidebar"
                  onclick={() => patchUi({ collapsed: true })}
                >
                  <CollapseIcon />
                </button>
              </span>
            </div>
            <ul class={`${x(shell.navList)} ${x(ui.wFull, ui.minW0)}`}>
              <li class={`${menuLabel()} ${x(ui.minW0)}`}>Account</li>
              {ACCOUNT_TABS.map((t) => (
                <li key={t.id} class={x(ui.minW0)}>
                  <a
                    href={hrefFor(r, { view: "account", acctab: t.id })}
                    class={`${menuItem({ highlighted: r.acctab === t.id })} ${x(ui.minW0, ui.plainLink)}`}
                    aria-current={r.acctab === t.id ? "page" : undefined}
                    onclick={(e: Event) =>
                      linkTo(e, () => navigate({ view: "account", acctab: t.id }))
                    }
                  >
                    <ViewIcon id={t.id} />
                    <span class={x(ui.minW0, ui.flex1, ui.truncate)}>{t.label}</span>
                  </a>
                </li>
              ))}
            </ul>
            <div class={x(shell.sideFoot)}>
              {showUpgrade && (
                <a
                  class={`${button({ size: "sm" })} ${x(ui.wFull, ui.mb1)}`}
                  href={hrefFor(r, { view: "account", acctab: "usage", upgrade: true })}
                  onclick={(e: Event) =>
                    linkTo(e, () => navigate({ view: "account", acctab: "usage", upgrade: true }))
                  }
                >
                  Upgrade to Pro
                </a>
              )}
              <p class={x(ui.m0, ui.minW0, ui.truncate, ui.textXs, ui.mutedText)} title={email()}>
                {email()}
              </p>
            </div>
          </aside>
          <div class={x(shell.content)}>
            <main class={x(shell.main)} id="console-main" tabindex={-1}>
              <div class={x(shell.mainHead)}>
                {shellUi().collapsed && (
                  <span class={x(shell.onlyDesktop)}>
                    <button
                      type="button"
                      class={button({ variant: "ghost", size: "iconSm" })}
                      title="Expand sidebar"
                      aria-label="Expand sidebar"
                      onclick={() => patchUi({ collapsed: false })}
                    >
                      <ExpandIcon />
                    </button>
                  </span>
                )}
                <span class={x(shell.onlyMobile)}>
                  <button
                    type="button"
                    class={button({ variant: "ghost", size: "iconSm" })}
                    title="Open navigation"
                    aria-label="Open navigation"
                    onclick={() => patchUi({ drawer: true })}
                  >
                    <MenuIcon />
                  </button>
                </span>
                <h1
                  class={x(ui.textXl, ui.fontSemibold, ui.m0, ui.minW0, ui.flex1, ui.truncate)}
                  title={hubTitle(r)}
                >
                  {hubTitle(r)}
                </h1>
              </div>
              <div class={x(shell.onlyMobileBlock)}>
                <nav class={`${tabsList()} ${x(ui.wFull, ui.minW0)}`} aria-label="Account">
                  {ACCOUNT_TABS.map((t) => (
                    <a
                      key={t.id}
                      href={hrefFor(r, { view: "account", acctab: t.id })}
                      aria-current={r.acctab === t.id ? "page" : undefined}
                      class={`${tabsTab({ selected: r.acctab === t.id })} ${x(ui.plainLink)}`}
                      onclick={(e: Event) =>
                        linkTo(e, () => navigate({ view: "account", acctab: t.id }))
                      }
                    >
                      {t.label}
                    </a>
                  ))}
                </nav>
              </div>
              <div class={x(ui.flexCol, ui.gap3, ui.minW0)}>{hubPanel}</div>
            </main>
          </div>
        </div>
      )}
      {(r.view === "admin" || r.view === "admin-users" || r.view === "admin-apps") && (
        <div class={x(shell.drawer)}>
          <div class={x(shell.content)}>
            <main class={x(shell.main)} id="console-main" tabindex={-1}>
              <div class={x(shell.mainHead)}>
                <h1
                  class={x(ui.textXl, ui.fontSemibold, ui.m0, ui.minW0, ui.flex1, ui.truncate)}
                  title={VIEW_TITLES[r.view]}
                >
                  {VIEW_TITLES[r.view]}
                </h1>
              </div>
              <AdminSectionNav route={r} onNavigate={(next) => navigate(next)} />
              <div class={x(ui.flexCol, ui.gap3, ui.minW0)}>{accountPanel}</div>
            </main>
          </div>
        </div>
      )}
      {shellUi().paletteOpen && (
        <Palette
          apps={list}
          slug={r.app}
          view={r.view}
          isAdmin={isAdmin()}
          onNavigate={(next) => navigate(next)}
          execCtx={webmcpCtx}
          onMutated={() => {
            void reloadApps();
            refreshDetail();
          }}
          onClose={() => patchUi({ paletteOpen: false })}
        />
      )}
      {pendingConfirm() && (
        <Dialog
          defaultOpen
          onOpenChange={(open) => {
            if (!open)
              pendingConfirm()?.reject(
                new Error(`"${pendingConfirm()?.action.name}" was cancelled — nothing ran.`),
              );
          }}
        >
          <DialogBackdrop class={dialogBackdrop()} />
          <DialogContent
            data-confirm-modal
            class={`${dialogContent({ size: "sm" })} ${x(ui.minW0)}`}
            aria-label={`Confirm ${pendingConfirm()?.action.title ?? "action"}`}
          >
            <h3
              class={x(ui.m0, ui.mb2, ui.minW0, ui.truncate, ui.textBase, ui.fontSemibold)}
              title={pendingConfirm()?.action.title}
            >
              Run "{pendingConfirm()?.action.title}"?
            </h3>
            <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm, ui.mutedText)}>
              An in-browser agent asked to run this consequential action as you. Target:{" "}
              <code class={x(shell.code)}>{confirmTargetOf(pendingConfirm()?.input ?? {})}</code>.
              Confirm only if you asked for this.
            </p>
            <details class={x(ui.mt2, ui.minW0, ui.textSm)}>
              <summary class={x(ui.cursorPointer, ui.mutedText)}>Input</summary>
              <pre class={`${x(shell.codeBlock)} ${x(ui.mt1, ui.minW0)}`}>
                {JSON.stringify(pendingConfirm()?.input, null, 2)}
              </pre>
            </details>
            <div class={dialogFooter()}>
              <button
                type="button"
                class={button({ variant: "ghost" })}
                onclick={() =>
                  pendingConfirm()?.reject(
                    new Error(`"${pendingConfirm()?.action.name}" was cancelled — nothing ran.`),
                  )
                }
              >
                Cancel
              </button>
              <button
                type="button"
                data-confirm-ok
                class={button({ variant: "destructive" })}
                onclick={() => pendingConfirm()?.resolve()}
              >
                Confirm
              </button>
            </div>
          </DialogContent>
        </Dialog>
      )}
    </div>
  );
}

function ViewIcon({ id }: { id: ViewId }) {
  switch (id) {
    case "overview":
      return <OverviewIcon />;
    case "metrics":
      return <MetricsIcon />;
    case "actions":
      return <ActionsIcon />;
    case "deploys":
      return <DeploysIcon />;
    case "code":
      return <CodeIcon />;
    case "logs":
      return <LogsIcon />;
    case "errors":
      return <ErrorsIcon />;
    case "secrets":
      return <SecretsIcon />;
    case "settings":
      return <SettingsIcon />;
    case "d1":
      return <DatabaseIcon />;
    case "admin":
      return <ShieldIcon />;
    case "connections":
      return <SecretsIcon />;
    case "usage":
      return <MetricsIcon />;
    case "account":
      return <AccountIcon />;
    case "r2":
    case "do":
      return <DatabaseIcon />;
  }
}

function ViewBody(props: {
  route: Route;
  app: AppDetail;
  plan: string;
  slug: string;
  metrics: Panel<{ hours: number; summary: MetricsSummary }>;
  actions: ActionsPanel;
  errors: Panel<ErrorsSummary>;
  logs: Panel<LogLine[]>;
  secrets: Panel<SecretsSummary>;
  collaborators: Panel<CollaboratorsSummary>;
  domains: Panel<DomainsSummary>;
  expanded: string[];
  onToggleExpand: (id: string) => void;
  onLoadMore: () => void;
  onRefreshLogs: () => void;
  onPickSha: (sha: string | null) => void;
  onShowChanges: (sha: string) => void;
  onSwitchCodeTab: (tab: "files" | "changes") => void;
  onJumpToIssue: (fingerprint: string) => void;
  /** A Logs "View issue" pick for the Errors view to expand, then consume. */
  jumpToIssue: string | null;
  onJumpConsumed: () => void;
  /** A `?deploy=` deep link for the Deploys view to expand, then consume. */
  jumpToDeploy: string | null;
  onDeployJumpConsumed: () => void;
  onCollaboratorsChanged: () => void;
  onAddDomain: (hostname: string) => Promise<void>;
  onRefreshDomains: () => Promise<void>;
  onRemoveDomain: () => Promise<void>;
  onRetry: () => void;
  onSecretsChanged: () => void;
  onRefreshDetail: () => void;
  onDeleted: () => void;
  /** Switch the current app's view (ViewBody is outside `navigate`'s scope). */
  onView: (view: ViewId) => void;
  /** Canonical URL for a view, for the overview's "View all" links. */
  viewHref: (view: ViewId) => string;
  /** Patch the route (views with their own URL state, e.g. D1). */
  onRoute: (next: Partial<Route>) => void;
}) {
  switch (props.route.view) {
    case "overview":
      return (
        <OverviewView
          app={props.app}
          metrics={props.metrics}
          actions={props.actions}
          errors={props.errors}
          onView={props.onView}
          viewHref={props.viewHref}
          onRetry={props.onRetry}
        />
      );
    case "metrics":
      return <MetricsView metrics={props.metrics} onRetry={props.onRetry} />;
    case "actions":
      return (
        <ActionsView panel={props.actions} onMore={props.onLoadMore} onRetry={props.onRetry} />
      );
    case "deploys":
      return (
        <DeploysView
          app={props.app}
          expanded={props.expanded}
          onToggle={props.onToggleExpand}
          onRolledBack={props.onRefreshDetail}
          onShowChanges={props.onShowChanges}
          jumpToDeploy={props.jumpToDeploy}
          onJumpConsumed={props.onDeployJumpConsumed}
        />
      );
    case "code":
      return (
        <CodeView
          key={props.route.sha ?? "live"}
          slug={props.app.slug}
          deploys={props.app.deploys}
          initialSha={props.route.sha}
          initialTab={props.route.codeTab ?? "files"}
          onPickSha={props.onPickSha}
          onSwitchTab={props.onSwitchCodeTab}
        />
      );
    case "logs":
      return (
        <LogsView
          slug={props.slug}
          panel={props.logs}
          onRetry={props.onRetry}
          onJumpToIssue={props.onJumpToIssue}
        />
      );
    case "errors":
      return (
        <ErrorsView
          slug={props.slug}
          panel={props.errors}
          onRetry={props.onRetry}
          jump={props.jumpToIssue}
          onJumpConsumed={props.onJumpConsumed}
        />
      );
    case "secrets":
      return (
        <SecretsView
          canWrite={props.app.role === "owner"}
          slug={props.app.slug}
          panel={props.secrets}
          onRetry={props.onRetry}
          onChanged={props.onSecretsChanged}
        />
      );
    case "settings":
      return (
        <SettingsView
          app={props.app}
          plan={props.plan}
          onRefresh={props.onRefreshDetail}
          onDeleted={props.onDeleted}
          collaborators={props.collaborators}
          onCollaboratorsRetry={props.onRetry}
          onCollaboratorsChanged={props.onCollaboratorsChanged}
          domains={props.domains}
          onAddDomain={props.onAddDomain}
          onRefreshDomains={props.onRefreshDomains}
          onRemoveDomain={props.onRemoveDomain}
          onRetryDomains={props.onRetry}
        />
      );
    case "d1":
      return props.app.role !== "owner" ? (
        <EmptyState icon={<DatabaseIcon />} title="D1 is owner-only">
          Only the app owner can open this database for now.
        </EmptyState>
      ) : (
        <D1View canWrite route={props.route} setRoute={props.onRoute} slug={props.app.slug} />
      );
    case "r2":
      return props.app.role !== "owner" ? (
        <EmptyState icon={<DatabaseIcon />} title="R2 is owner-only">
          Only the app owner can open this bucket browser for now.
        </EmptyState>
      ) : (
        <R2View slug={props.app.slug} />
      );
    case "do":
      return props.app.role !== "owner" ? (
        <EmptyState icon={<DatabaseIcon />} title="Durable Objects are owner-only">
          Only the app owner can open this panel for now.
        </EmptyState>
      ) : (
        <DoView slug={props.app.slug} />
      );
  }
}
