import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";

import { Tabs, TabsList, TabsPanel, TabsTab } from "@ilha/ui-sdk/tabs";
import { alert } from "coatx/alert";
import { button } from "coatx/button";
import { card, cardContent, cardTitle } from "coatx/card";
import { menuItem } from "coatx/menu";
import { skeleton } from "coatx/skeleton";
import { tabs, tabsList, tabsPanel, tabsTab } from "coatx/tabs";
import { x, ui } from "../ui.stylex.ts";
import { d1run } from "../actions/data-d1.ts";
import type { D1DatabasesInput, D1DatabasesOutput } from "../actions/data-d1.ts";
import type { Route } from "../common.tsx";
import { linkTo } from "../common.tsx";
import { DatabaseIcon } from "../icons.tsx";
import { BackupsPanel } from "../data/d1/backups.tsx";
import { D1Editor } from "../data/d1/panel.tsx";
import { DataEmptyState } from "../data/shared.tsx";

const s = stylex.create({
  skeletonTitle: { height: "1.75rem", width: "10rem" },
  skeletonRow: { height: "1.5rem", width: "100%" },
  skeletonGrid: { height: "6rem", width: "100%" },
  tabRow: {
    borderBottomWidth: "1px",
    borderBottomStyle: "solid",
    overflowX: "auto",
    paddingInline: "1rem",
    paddingTop: "0.5rem",
  },
  mainHeight: {
    "@media (min-width: 768px)": { height: "calc(100dvh - 124px)" },
  },
});

type DatabasesState =
  | { kind: "loading" }
  | { kind: "error"; message: string }
  | { kind: "ready"; value: D1DatabasesOutput };

/** One in-flight (or finished) fetch per app. Failures evict the entry so
 * a retry fetches again. */
const databasesCache = new Map<string, Promise<D1DatabasesOutput>>();

const fetchDatabases = (slug: string): Promise<D1DatabasesOutput> => {
  const cached = databasesCache.get(slug);
  if (cached !== undefined) {
    return cached;
  }
  const pending = d1run<D1DatabasesInput, D1DatabasesOutput>("d1_databases", {
    slug,
  });
  databasesCache.set(slug, pending);
  pending.catch(() => {
    if (databasesCache.get(slug) === pending) {
      databasesCache.delete(slug);
    }
  });
  return pending;
};
/** The app's declared D1 binding, fetched once per app (not per mount). */
const useDatabases = (slug: string): DatabasesState & { retry: () => void } => {
  const state = atom<DatabasesState>({ kind: "loading" });
  const started = atom("");

  const load = () => {
    const key = slug;
    started.set(key);
    state.set({ kind: "loading" });
    fetchDatabases(slug).then(
      (value) => {
        if (started() === key) {
          state.set({ kind: "ready", value });
        }
      },
      (error: unknown) => {
        if (started() === key) {
          state.set({
            kind: "error",
            message: error instanceof Error ? error.message : String(error),
          });
        }
      },
    );
  };

  if (started() !== slug) {
    load();
  }

  const current = state();
  return {
    ...current,
    retry: () => {
      databasesCache.delete(slug);
      started.set("");
    },
  };
};

/** `d1` view body: the single declared database, editor, and empty states. */
export function D1View({
  canWrite,
  route,
  setRoute,
  slug,
}: {
  /** False for collaborators: D1 editing stays owner-only. */
  canWrite: boolean;
  route: Route;
  setRoute: (next: Partial<Route>) => void;
  slug: string;
}) {
  const databases = useDatabases(slug);
  // Remount the whole editor when the app changes, so table and schema
  // state never leaks across apps.
  const editorKey = `${slug}`;

  if (databases.kind === "error") {
    return (
      <div class={x(ui.flexCol, ui.gap3, ui.minW0)}>
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="D1">
          <div class={`${cardContent()} ${x(ui.minW0)}`}>
            <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="D1">
              D1
            </h2>
            <div class={alert({ variant: "destructive" })} role="alert">
              <span class={x(ui.minW0)}>{databases.message}</span>
            </div>
            <div>
              <button type="button" class={button({ size: "sm" })} onclick={databases.retry}>
                Retry
              </button>
            </div>
          </div>
        </section>
      </div>
    );
  }

  if (databases.kind === "loading") {
    return (
      <div class={x(ui.flexCol, ui.gap3, ui.minW0)} aria-label="Loading D1">
        <div class={`${card()} ${x(ui.minW0)}`}>
          <div class={`${cardContent()} ${x(ui.minW0, ui.gap2)}`}>
            <div class={`${skeleton()} ${x(s.skeletonTitle)}`} />
            <div class={`${skeleton()} ${x(s.skeletonRow)}`} />
            <div class={`${skeleton()} ${x(s.skeletonGrid)}`} />
          </div>
        </div>
      </div>
    );
  }

  // At most one database per app (deploy validation refuses a second), so
  // the single binding is used directly: no picker, no list.
  const binding = databases.value.databases[0]?.binding;

  if (binding === undefined) {
    return (
      <div class={x(ui.flexCol, ui.gap3, ui.minW0)}>
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="D1">
          <div class={`${cardContent()} ${x(ui.minW0)}`}>
            <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="D1">
              D1
            </h2>
            <DataEmptyState
              title="No D1 databases yet"
              hint="Add a d1_databases binding to the app config and deploy, then browse tables here. The D1 guide in Docs shows the config."
              action={
                <a
                  class={button({ size: "sm" })}
                  href="/agents/backend/database"
                  target="_blank"
                  rel="noopener noreferrer"
                >
                  D1 guide
                </a>
              }
            />
          </div>
        </section>
      </div>
    );
  }

  // No wrapping card: the tab row + table rail + grid sit directly on the
  // main panel, which is itself the surface. On wide screens the view
  // takes the panel's full height (main is 100dvh minus its padding and
  // title) and the grid scrolls inside it.
  return (
    <div class={`${x(ui.flexCol, ui.gap3, ui.minW0)} ${x(s.mainHeight)}`}>
      {canWrite ? null : (
        <div class={`${alert()} ${x(ui.minW0)}`} role="note">
          <span class={x(ui.minW0, ui.breakWords)}>
            D1 editing is owner-only. You can browse tables and rows, but only the app owner can
            insert, edit, or delete rows.
          </span>
        </div>
      )}
      <div class={x(ui.flex, ui.minH0, ui.minW0, ui.flex1)}>
        <D1DatabaseView
          key={editorKey}
          binding={binding}
          canWrite={canWrite}
          route={route}
          setRoute={setRoute}
          slug={slug}
        />
      </div>
    </div>
  );
}

/** The single database's Tables/Backups tabs. Keyed per app by the caller,
 * so the picked tab resets when the app changes. No wrapping card: the tab
 * row and panels sit directly on the main panel surface. */
function D1DatabaseView({
  binding,
  canWrite,
  route,
  setRoute,
  slug,
}: {
  binding: string;
  canWrite: boolean;
  route: Route;
  setRoute: (next: Partial<Route>) => void;
  slug: string;
}) {
  const tab = atom<"tables" | "backups">("tables");
  // Backups are owner-only (the list and download routes 404 for
  // collaborators), so collaborators get no Backups tab at all.
  const tabs_: readonly ("tables" | "backups")[] = canWrite ? ["tables", "backups"] : ["tables"];

  return (
    <Tabs
      value={tab()}
      onValueChange={(value) => {
        if (value === "tables" || value === "backups") {
          tab.set(value);
        }
      }}
      class={`${tabs()} ${x(ui.minH0, ui.minW0, ui.flex1, ui.flexCol)}`}
    >
      <div class={`${x(s.tabRow, ui.hairline)}`}>
        <TabsList class={tabsList({ variant: "line" })} aria-label="D1 views">
          <TabsTab
            value="tables"
            class={(state) => tabsTab({ selected: state.selected, variant: "line" })}
          >
            Tables
          </TabsTab>
          {canWrite ? (
            <TabsTab
              value="backups"
              class={(state) => tabsTab({ selected: state.selected, variant: "line" })}
            >
              Backups
            </TabsTab>
          ) : null}
        </TabsList>
      </div>
      {tab() === "backups" && canWrite ? (
        <TabsPanel
          value="backups"
          class={`${tabsPanel()} ${x(ui.minH0, ui.minW0, ui.flex1, ui.flexCol)}`}
        >
          <BackupsPanel binding={binding} canWrite={canWrite} slug={slug} />
        </TabsPanel>
      ) : (
        <TabsPanel
          value="tables"
          class={`${tabsPanel()} ${x(ui.minH0, ui.minW0, ui.flex1, ui.flexCol)}`}
        >
          <D1Editor
            binding={binding}
            canWrite={canWrite}
            route={route}
            setRoute={setRoute}
            slug={slug}
          />
        </TabsPanel>
      )}
    </Tabs>
  );
}

/** Sidebar Data entry: a plain `D1` row. The app declares at most one
 * database and the view uses its binding directly, so there is no nested
 * list and no count badge. */
export function D1Nav({
  active,
  href,
  setRoute,
}: {
  /** Whether the D1 view is showing. */
  active: boolean;
  /** Canonical URL for the D1 view (real link: new-tab keeps working). */
  href: string;
  setRoute: (next: Partial<Route>) => void;
}) {
  return (
    <li class={x(ui.minW0)}>
      <a
        href={href}
        class={`${menuItem({ highlighted: active })} ${x(ui.minW0, ui.plainLink)}`}
        aria-current={active ? "page" : undefined}
        onclick={(e: Event) => linkTo(e, () => setRoute({ view: "d1" }))}
      >
        <DatabaseIcon />
        <span class={x(ui.minW0, ui.flex1, ui.truncate)}>D1</span>
      </a>
    </li>
  );
}
